use gpui::{AnyElement, ElementId, Hsla, ObjectFit, div, img, prelude::*, px};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Parsed representation of a server bot avatar URL such as
/// `/api/v1/bots/{bot_id}/avatar?v={version}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBotAvatarUrl {
    pub bot_id: String,
    pub version: Option<String>,
}

const BOT_AVATAR_URL_PREFIX: &str = "/api/v1/bots/";
const BOT_AVATAR_URL_SUFFIX: &str = "/avatar";
const KNOWN_AVATAR_EXTENSIONS: &[&str] = &["png", "jpg", "webp"];
const MAX_CACHE_SEGMENT_LEN: usize = 96;

/// Returns `true` if `seg` is a safe single URL path segment (no traversal,
/// slashes, percent-encoded separators, whitespace, or control chars).
fn is_safe_path_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." || seg.contains("..") {
        return false;
    }
    seg.bytes().all(|b| {
        b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.'
    })
}

/// Parses a relative bot avatar URL like `/api/v1/bots/{bot_id}/avatar?v={version}`
/// into its `bot_id` and optional `version`. Rejects malformed URLs and path traversal.
pub fn parse_bot_avatar_url(raw: &str) -> Option<ParsedBotAvatarUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('#') {
        return None;
    }

    let (path, query) = match trimmed.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (trimmed, None),
    };

    let rest = path.strip_prefix(BOT_AVATAR_URL_PREFIX)?;
    let bot_id = rest.strip_suffix(BOT_AVATAR_URL_SUFFIX)?;
    if !is_safe_path_segment(bot_id) {
        return None;
    }

    let mut version: Option<String> = None;
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "v"
            {
                let v = v.trim();
                if !v.is_empty() {
                    if !is_safe_path_segment(v) {
                        return None;
                    }
                    version = Some(v.to_string());
                }
            }
        }
    }

    Some(ParsedBotAvatarUrl {
        bot_id: bot_id.to_string(),
        version,
    })
}

/// Maps a safe raster image MIME type to a canonical file extension.
pub fn avatar_extension_for_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or("").trim();
    if base.eq_ignore_ascii_case("image/png") {
        Some("png")
    } else if base.eq_ignore_ascii_case("image/jpeg") || base.eq_ignore_ascii_case("image/jpg") {
        Some("jpg")
    } else if base.eq_ignore_ascii_case("image/webp") {
        Some("webp")
    } else {
        None
    }
}

fn sanitize_cache_segment(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_CACHE_SEGMENT_LEN));
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if out.len() >= MAX_CACHE_SEGMENT_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_extension(ext: &str) -> &'static str {
    let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    match normalized.as_str() {
        "png" => "png",
        "jpg" | "jpeg" => "jpg",
        "webp" => "webp",
        _ => "png",
    }
}

/// Produces a sanitized disk cache filename keyed by `<bot_id>-<avatar_version>.<ext>`
/// so replacing a bot's avatar automatically busts the cache.
pub fn safe_bot_avatar_cache_filename(bot_id: &str, version: Option<&str>, ext: &str) -> String {
    let safe_id = sanitize_cache_segment(bot_id, "bot");
    let safe_version = version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|v| sanitize_cache_segment(v, "default"))
        .unwrap_or_else(|| "default".to_string());
    let safe_ext = sanitize_extension(ext);
    format!("{safe_id}-{safe_version}.{safe_ext}")
}

/// Canonical in-memory cache and in-flight dedup key for `(bot_id, avatar_version)`.
pub fn bot_avatar_cache_key(bot_id: &str, version: Option<&str>) -> String {
    let v = version.map(str::trim).unwrap_or("");
    format!("{bot_id}::{v}")
}

/// Tracks cached local avatar files, in-flight downloads, failed lookups, and
/// `space_id -> (bot_id, avatar_version)` mapping for fast UI lookups.
#[derive(Debug, Default)]
pub struct BotAvatarCache {
    /// Maps `bot_avatar_cache_key(bot_id, version)` -> local disk file path.
    pub paths: HashMap<String, PathBuf>,
    /// In-flight download dedup set keyed by `bot_avatar_cache_key(bot_id, version)`.
    pub fetching: HashSet<String>,
    /// Cache keys that failed to download (e.g. 404 or network error); cleared on invalidation.
    pub failed: HashSet<String>,
    /// Lookup from `space_id` -> `(bot_id, avatar_version)` for space-keyed surfaces
    /// (e.g. `@` mention picker or items lacking an explicit avatar URL).
    pub by_space: HashMap<String, (String, Option<String>)>,
}

impl BotAvatarCache {
    /// Returns the cached disk path for `(bot_id, version)` if known and present.
    pub fn resolve_path(&self, bot_id: &str, version: Option<&str>) -> Option<PathBuf> {
        let version = version.map(str::trim).filter(|s| !s.is_empty())?;
        let key = bot_avatar_cache_key(bot_id, Some(version));
        self.paths.get(&key).cloned()
    }

    /// Parses a relative avatar URL (`/api/v1/bots/{bot_id}/avatar?v={version}`)
    /// and returns the cached disk path if available.
    pub fn resolve_path_from_url(&self, avatar_url: &str) -> Option<PathBuf> {
        let parsed = parse_bot_avatar_url(avatar_url)?;
        self.resolve_path(&parsed.bot_id, parsed.version.as_deref())
    }

    /// Looks up the maintainer bot for `space_id` and returns its cached avatar path.
    pub fn resolve_path_for_space(&self, space_id: &str) -> Option<PathBuf> {
        let (bot_id, version) = self.by_space.get(space_id)?;
        self.resolve_path(bot_id, version.as_deref())
    }

    /// Checks whether a cached file for `(bot_id, version)` already exists on disk
    /// under `cache_dir` with any supported raster extension.
    pub fn find_existing_on_disk(
        cache_dir: &Path,
        bot_id: &str,
        version: Option<&str>,
    ) -> Option<PathBuf> {
        let version = version.map(str::trim).filter(|s| !s.is_empty())?;
        for ext in KNOWN_AVATAR_EXTENSIONS {
            let candidate = cache_dir.join(safe_bot_avatar_cache_filename(bot_id, Some(version), ext));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// Clears cached, failed, and in-flight entries for `bot_id` whose version differs
    /// from `keep_version` (or all entries if `keep_version` is `None`).
    pub fn invalidate_bot(&mut self, bot_id: &str, keep_version: Option<&str>) {
        let prefix = format!("{bot_id}::");
        let keep_key = keep_version
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|v| bot_avatar_cache_key(bot_id, Some(v)));
        let should_drop = |k: &String| {
            if !k.starts_with(&prefix) {
                return false;
            }
            match keep_key.as_deref() {
                Some(keep) => k.as_str() != keep,
                None => true,
            }
        };
        self.paths.retain(|k, _| !should_drop(k));
        self.failed.retain(|k| !should_drop(k));
        self.fetching.retain(|k| !should_drop(k));
    }

    /// Updates the `space_id -> (bot_id, avatar_version)` lookup entry.
    pub fn record_bot_space(&mut self, bot_id: &str, space_id: &str, avatar_version: Option<&str>) {
        let normalized_ver = avatar_version
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.by_space
            .insert(space_id.to_string(), (bot_id.to_string(), normalized_ver));
    }
}

/// Renders a crisp circular bot avatar at `size_px` with a subtle border ring.
/// Displays `img(path)` clipped to a circle when `avatar_path` is ready, and
/// falls back cleanly to the emoji `fallback_icon` while loading, unset, or errored.
pub fn render_bot_avatar(
    id: impl Into<ElementId>,
    avatar_path: Option<PathBuf>,
    fallback_icon: &str,
    size_px: f32,
    border_color: Hsla,
    bg_color: Hsla,
    text_color: Hsla,
) -> AnyElement {
    let icon_text = if fallback_icon.trim().is_empty() {
        "🤖".to_string()
    } else {
        fallback_icon.trim().to_string()
    };

    let base = div()
        .id(id)
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .rounded_full()
        .overflow_hidden()
        .border_1()
        .border_color(border_color)
        .flex()
        .items_center()
        .justify_center();

    if let Some(path) = avatar_path {
        base.child(
            img(path)
                .w_full()
                .h_full()
                .rounded_full()
                .object_fit(ObjectFit::Cover),
        )
        .into_any_element()
    } else {
        base.bg(bg_color)
            .text_size(px((size_px * 0.56).round().max(10.0)))
            .text_color(text_color)
            .child(icon_text)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bot_avatar_url_accepts_valid_relative_urls() {
        assert_eq!(
            parse_bot_avatar_url("/api/v1/bots/bot-123/avatar?v=a1b2c3d4e5f60718"),
            Some(ParsedBotAvatarUrl {
                bot_id: "bot-123".to_string(),
                version: Some("a1b2c3d4e5f60718".to_string()),
            })
        );
        assert_eq!(
            parse_bot_avatar_url("/api/v1/bots/space-bot-6vvbj9vo/avatar"),
            Some(ParsedBotAvatarUrl {
                bot_id: "space-bot-6vvbj9vo".to_string(),
                version: None,
            })
        );
        assert_eq!(
            parse_bot_avatar_url("  /api/v1/bots/ti_bot.1/avatar?foo=bar&v=deadbeef  "),
            Some(ParsedBotAvatarUrl {
                bot_id: "ti_bot.1".to_string(),
                version: Some("deadbeef".to_string()),
            })
        );
        assert_eq!(
            parse_bot_avatar_url("/api/v1/bots/ti-root/avatar?v="),
            Some(ParsedBotAvatarUrl {
                bot_id: "ti-root".to_string(),
                version: None,
            })
        );
    }

    #[test]
    fn parse_bot_avatar_url_rejects_traversal_and_malformed_urls() {
        let invalid = [
            "",
            "   ",
            "https://evil.example/api/v1/bots/bot-1/avatar?v=abc",
            "/api/v1/bots//avatar",
            "/api/v1/bots/./avatar",
            "/api/v1/bots/../avatar",
            "/api/v1/bots/a..b/avatar",
            "/api/v1/bots/a/b/avatar",
            "/api/v1/bots/bot%2f1/avatar",
            "/api/v1/bots/bot%2e%2e/avatar",
            "/api/v1/bots/bot\\1/avatar",
            "/api/v1/bots/bot-1/avatar?v=../secret",
            "/api/v1/bots/bot-1/avatar?v=abc#frag",
            "/api/v1/bots/bot-1/other",
            "/api/v2/bots/bot-1/avatar",
        ];
        for url in invalid {
            assert_eq!(parse_bot_avatar_url(url), None, "expected None for {url:?}");
        }
    }

    #[test]
    fn safe_bot_avatar_cache_filename_sanitizes_and_busts_version() {
        assert_eq!(
            safe_bot_avatar_cache_filename("space-bot-123", Some("abcd1234"), "png"),
            "space-bot-123-abcd1234.png"
        );
        assert_eq!(
            safe_bot_avatar_cache_filename("space-bot-123", Some("ef567890"), "image/jpeg"),
            "space-bot-123-ef567890.png"
        );
        assert_eq!(
            safe_bot_avatar_cache_filename("space-bot-123", Some("ef567890"), "jpeg"),
            "space-bot-123-ef567890.jpg"
        );
        assert_eq!(
            safe_bot_avatar_cache_filename("space-bot-123", None, "webp"),
            "space-bot-123-default.webp"
        );
        let hostile = safe_bot_avatar_cache_filename("../../etc/passwd", Some("../v1/2?x"), ".svg");
        assert!(!hostile.contains('/'));
        assert!(!hostile.contains('\\'));
        assert!(!hostile.contains(".."));
        assert!(hostile.ends_with(".png"));
    }

    #[test]
    fn avatar_extension_for_mime_maps_safe_raster_types() {
        assert_eq!(avatar_extension_for_mime("image/png"), Some("png"));
        assert_eq!(avatar_extension_for_mime("image/png; charset=utf-8"), Some("png"));
        assert_eq!(avatar_extension_for_mime("image/jpeg"), Some("jpg"));
        assert_eq!(avatar_extension_for_mime("IMAGE/WEBP"), Some("webp"));
        assert_eq!(avatar_extension_for_mime("image/svg+xml"), None);
        assert_eq!(avatar_extension_for_mime("text/html"), None);
    }

    #[test]
    fn bot_avatar_cache_lookup_and_invalidation() {
        let mut cache = BotAvatarCache::default();
        let k1 = bot_avatar_cache_key("bot-a", Some("v1"));
        let k2 = bot_avatar_cache_key("bot-a", Some("v2"));
        let kb = bot_avatar_cache_key("bot-b", Some("vb"));

        cache.paths.insert(k1.clone(), PathBuf::from("/tmp/bot-a-v1.png"));
        cache.failed.insert(k1.clone());
        cache.fetching.insert(k2.clone());
        cache.paths.insert(kb.clone(), PathBuf::from("/tmp/bot-b-vb.png"));
        cache.record_bot_space("bot-a", "space-a", Some("v1"));

        assert_eq!(
            cache.resolve_path("bot-a", Some("v1")),
            Some(PathBuf::from("/tmp/bot-a-v1.png"))
        );
        assert_eq!(
            cache.resolve_path_from_url("/api/v1/bots/bot-a/avatar?v=v1"),
            Some(PathBuf::from("/tmp/bot-a-v1.png"))
        );
        assert_eq!(cache.resolve_path("bot-a", Some("v2")), None);
        assert_eq!(
            cache.resolve_path_for_space("space-a"),
            Some(PathBuf::from("/tmp/bot-a-v1.png"))
        );

        // Invalidate bot-a keeping v2: v1 path & failed cleared, v2 in-flight preserved, bot-b untouched
        cache.invalidate_bot("bot-a", Some("v2"));
        assert!(!cache.paths.contains_key(&k1));
        assert!(!cache.failed.contains(&k1));
        assert!(cache.fetching.contains(&k2));
        assert!(cache.paths.contains_key(&kb));
    }
}
