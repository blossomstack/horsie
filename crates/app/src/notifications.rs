//! Native macOS desktop notifications (`UNUserNotificationCenter`) for server notification
//! events (#HorsieDev/28), with graceful no-op fallback for unbundled runs and non-macOS targets.

use futures::channel::mpsc as futures_mpsc;
use horsie_core::InboxSeverity;
use horsie_server::notifications::NotificationPayload;

const MAX_BODY_CHARS: usize = 240;

pub const USER_INFO_SPACE_ID: &str = "space_id";
pub const USER_INFO_SESSION_ID: &str = "session_id";
pub const USER_INFO_REQUEST_ID: &str = "request_id";
pub const USER_INFO_EVENT_TYPE: &str = "event_type";

/// Notification event forwarded from the embedded server's local hook to the GPUI main thread.
#[derive(Debug, Clone)]
pub struct DesktopNotificationEvent {
    pub payload: NotificationPayload,
    #[allow(dead_code)]
    pub severity: InboxSeverity,
}

/// Target extracted from a clicked native notification's `userInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NotificationClickTarget {
    pub space_id: Option<String>,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub event_type: Option<String>,
}

impl NotificationClickTarget {
    pub fn has_navigation_target(&self) -> bool {
        self.session_id.is_some() || self.space_id.is_some()
    }
}

/// Formatted native notification ready for OS delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedNotification {
    pub title: String,
    pub body: String,
    pub thread_id: Option<String>,
    pub user_info: Vec<(String, String)>,
}

/// Snapshot of the desktop UI's active focus state used to decide suppression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveDesktopContext<'a> {
    pub app_is_frontmost: bool,
    pub viewing_chat: bool,
    pub active_space_id: &'a str,
    pub active_session_id: Option<&'a str>,
}

/// Returns `true` when a desktop notification should be suppressed because the Ti desktop app
/// is actively frontmost AND the user is already viewing that exact session.
pub fn should_suppress_notification(
    payload: &NotificationPayload,
    ctx: &ActiveDesktopContext<'_>,
) -> bool {
    if payload.event_type == "test" {
        return false;
    }
    if !ctx.app_is_frontmost || !ctx.viewing_chat {
        return false;
    }
    match (payload.session_id.as_deref(), ctx.active_session_id) {
        (Some(target_sess), Some(active_sess)) if !target_sess.trim().is_empty() => {
            target_sess == active_sess
        }
        _ => false,
    }
}

fn event_kind_label(payload: &NotificationPayload) -> &'static str {
    match payload.event_type.as_str() {
        "session_failed" => "Session failed",
        "session_waiting_for_input" => {
            let lower = payload.title.to_ascii_lowercase();
            if lower.starts_with("approval") {
                "Approval needed"
            } else if lower.starts_with("question") {
                "Question waiting"
            } else {
                "Input needed"
            }
        }
        "session_finished" => "Session finished",
        "session_interrupted" => "Session interrupted",
        "urgent_inbox" => "Urgent inbox",
        "test" => "Test notification",
        _ => "Notification",
    }
}

fn extract_session_subject(payload: &NotificationPayload) -> Option<&str> {
    let title = payload.title.trim();
    if title.is_empty() {
        return None;
    }
    for prefix in [
        "Session failed:",
        "Approval needed:",
        "Question waiting:",
        "Session finished:",
        "Session interrupted:",
    ] {
        if let Some(rest) = title.strip_prefix(prefix) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn truncate_compact(s: &str, max_chars: usize) -> String {
    let normalized = s
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" — ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let mut out: String = normalized.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Formats a server [`NotificationPayload`] into a concise native macOS notification with
/// clean title (`<space> — <event kind>`), concise body, and `userInfo` click payload.
pub fn format_notification(payload: &NotificationPayload) -> FormattedNotification {
    let kind_label = event_kind_label(payload);
    let space_prefix = payload
        .space_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Horsie");

    let title = format!("{space_prefix} — {kind_label}");

    let raw_body = payload.body.trim();
    let body = if payload.event_type == "test" {
        if raw_body.is_empty() {
            truncate_compact(&payload.title, MAX_BODY_CHARS)
        } else {
            truncate_compact(raw_body, MAX_BODY_CHARS)
        }
    } else if let Some(subject) = extract_session_subject(payload) {
        if raw_body.is_empty() {
            truncate_compact(subject, MAX_BODY_CHARS)
        } else if raw_body.contains(subject) {
            truncate_compact(raw_body, MAX_BODY_CHARS)
        } else {
            truncate_compact(&format!("{subject}: {raw_body}"), MAX_BODY_CHARS)
        }
    } else if raw_body.is_empty() {
        truncate_compact(&payload.title, MAX_BODY_CHARS)
    } else if payload.title.trim().is_empty() || raw_body.contains(payload.title.trim()) {
        truncate_compact(raw_body, MAX_BODY_CHARS)
    } else {
        truncate_compact(&format!("{}: {raw_body}", payload.title.trim()), MAX_BODY_CHARS)
    };

    let thread_id = payload
        .session_id
        .as_deref()
        .or(payload.space_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut user_info = Vec::new();
    if let Some(sid) = payload
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        user_info.push((USER_INFO_SPACE_ID.to_string(), sid.to_string()));
    }
    if let Some(sess_id) = payload
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        user_info.push((USER_INFO_SESSION_ID.to_string(), sess_id.to_string()));
    }
    if let Some(req_id) = payload
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        user_info.push((USER_INFO_REQUEST_ID.to_string(), req_id.to_string()));
    }
    if !payload.event_type.trim().is_empty() {
        user_info.push((
            USER_INFO_EVENT_TYPE.to_string(),
            payload.event_type.trim().to_string(),
        ));
    }

    FormattedNotification {
        title,
        body,
        thread_id,
        user_info,
    }
}

/// Parses click-to-open target fields from notification `userInfo` key-value pairs.
pub fn parse_click_target(user_info: &[(String, String)]) -> NotificationClickTarget {
    let find = |key: &str| -> Option<String> {
        user_info
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    NotificationClickTarget {
        space_id: find(USER_INFO_SPACE_ID),
        session_id: find(USER_INFO_SESSION_ID),
        request_id: find(USER_INFO_REQUEST_ID),
        event_type: find(USER_INFO_EVENT_TYPE),
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{
        FormattedNotification, NotificationClickTarget, USER_INFO_EVENT_TYPE, USER_INFO_REQUEST_ID,
        USER_INFO_SESSION_ID, USER_INFO_SPACE_ID, parse_click_target,
    };
    use block2::RcBlock;
    use futures::channel::mpsc as futures_mpsc;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, ProtocolObject};
    use objc2::{MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::NSApplication;
    use objc2_foundation::{
        MainThreadMarker, NSBundle, NSDictionary, NSError, NSMutableDictionary, NSObject,
        NSObjectProtocol, NSString,
    };
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
        UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
        UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };
    use std::cell::RefCell;
    use std::sync::OnceLock;

    static CLICK_TX: OnceLock<futures_mpsc::UnboundedSender<NotificationClickTarget>> =
        OnceLock::new();

    /// Returns `true` only when running inside a real macOS `.app` bundle with a non-empty
    /// `CFBundleIdentifier`. Calling `UNUserNotificationCenter::currentNotificationCenter()`
    /// from an unbundled CLI binary (`cargo run` / `cargo test`) throws an Objective-C
    /// exception (`NSInternalInconsistencyException`), so every UNUserNotificationCenter entry
    /// point guards on this check.
    pub fn is_bundled_app() -> bool {
        let bundle = NSBundle::mainBundle();
        let has_id = bundle
            .bundleIdentifier()
            .is_some_and(|id| !id.to_string().trim().is_empty());
        let is_app_bundle = bundle.bundlePath().to_string().ends_with(".app");
        has_id && is_app_bundle
    }

    pub fn is_app_active() -> bool {
        MainThreadMarker::new()
            .map(|mtm| NSApplication::sharedApplication(mtm).isActive())
            .unwrap_or(false)
    }

    struct NotificationDelegateIvars;

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TiNotificationDelegate"]
        #[ivars = NotificationDelegateIvars]
        struct TiNotificationDelegate;

        unsafe impl NSObjectProtocol for TiNotificationDelegate {}

        unsafe impl UNUserNotificationCenterDelegate for TiNotificationDelegate {
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present_notification(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                // We already suppress notifications for the currently focused session in Rust,
                // so any notification that reaches UNUserNotificationCenter (other sessions or
                // test notifications) should present as a banner with sound even when active.
                let opts = UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::Sound
                    | UNNotificationPresentationOptions::List;
                completion_handler.call((opts,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive_notification_response(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                completion_handler: &block2::DynBlock<dyn Fn()>,
            ) {
                let user_info = response.notification().request().content().userInfo();
                let mut pairs = Vec::new();
                for key in [
                    USER_INFO_SPACE_ID,
                    USER_INFO_SESSION_ID,
                    USER_INFO_REQUEST_ID,
                    USER_INFO_EVENT_TYPE,
                ] {
                    let ns_key = NSString::from_str(key);
                    let raw_val: Option<Retained<AnyObject>> =
                        unsafe { msg_send![&user_info, objectForKey: &*ns_key] };
                    if let Some(val) = raw_val {
                        if let Ok(ns_str) = val.downcast::<NSString>() {
                            pairs.push((key.to_string(), ns_str.to_string()));
                        }
                    }
                }
                let target = parse_click_target(&pairs);
                if let Some(tx) = CLICK_TX.get() {
                    let _ = tx.unbounded_send(target);
                }
                completion_handler.call(());
            }
        }
    );

    impl TiNotificationDelegate {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(NotificationDelegateIvars);
            unsafe { msg_send![super(this), init] }
        }
    }

    thread_local! {
        // UNUserNotificationCenter holds a weak reference to its delegate, so we keep it alive.
        static DELEGATE: RefCell<Option<Retained<TiNotificationDelegate>>> =
            const { RefCell::new(None) };
    }

    pub fn init() -> futures_mpsc::UnboundedReceiver<NotificationClickTarget> {
        let (tx, rx) = futures_mpsc::unbounded();
        let _ = CLICK_TX.set(tx);

        if !is_bundled_app() {
            tracing::debug!(
                "macOS UserNotifications inactive: process is not running inside a .app bundle"
            );
            return rx;
        }

        let Some(mtm) = MainThreadMarker::new() else {
            tracing::warn!("macOS UserNotifications init skipped: not on main thread");
            return rx;
        };

        let delegate = TiNotificationDelegate::new(mtm);
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let proto = ProtocolObject::from_ref(&*delegate);
        center.setDelegate(Some(proto));

        DELEGATE.with(|slot| {
            *slot.borrow_mut() = Some(delegate);
        });

        tracing::info!("initialized macOS UNUserNotificationCenter delegate");
        rx
    }

    pub fn request_authorization() {
        if !is_bundled_app() {
            return;
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let options = UNAuthorizationOptions::Alert
            | UNAuthorizationOptions::Sound
            | UNAuthorizationOptions::Badge;
        let block = RcBlock::new(|granted: Bool, err: *mut NSError| {
            if !err.is_null() {
                let err_ref = unsafe { &*err };
                tracing::warn!(
                    error = %err_ref.localizedDescription(),
                    "macOS notification authorization request failed"
                );
            } else if granted.as_bool() {
                tracing::info!("macOS notification authorization granted");
            } else {
                tracing::info!("macOS notification authorization denied by user");
            }
        });
        center.requestAuthorizationWithOptions_completionHandler(options, &block);
    }

    pub fn deliver(formatted: &FormattedNotification) -> Result<bool, String> {
        if !is_bundled_app() {
            tracing::debug!(
                title = %formatted.title,
                "skipping native macOS notification (unbundled binary)"
            );
            return Ok(false);
        }

        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&formatted.title));
        content.setBody(&NSString::from_str(&formatted.body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        if let Some(ref tid) = formatted.thread_id {
            content.setThreadIdentifier(&NSString::from_str(tid));
        }

        if !formatted.user_info.is_empty() {
            let dict: Retained<NSMutableDictionary<NSString, NSString>> =
                NSMutableDictionary::dictionaryWithCapacity(formatted.user_info.len());
            for (k, v) in &formatted.user_info {
                let ns_k = NSString::from_str(k);
                let ns_v = NSString::from_str(v);
                unsafe {
                    let _: () = msg_send![&dict, setObject: &*ns_v, forKey: &*ns_k];
                }
            }
            let any_dict: &NSDictionary = unsafe { &*(Retained::as_ptr(&dict) as *const NSDictionary) };
            unsafe {
                content.setUserInfo(any_dict);
            }
        }

        let id = format!("ti-notif-{}", uuid::Uuid::new_v4());
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&id),
            &content,
            None,
        );

        let center = UNUserNotificationCenter::currentNotificationCenter();
        let title_for_log = formatted.title.clone();
        let block = RcBlock::new(move |err: *mut NSError| {
            if !err.is_null() {
                let err_ref = unsafe { &*err };
                tracing::warn!(
                    title = %title_for_log,
                    error = %err_ref.localizedDescription(),
                    "failed to schedule macOS notification"
                );
            }
        });
        center.addNotificationRequest_withCompletionHandler(&request, Some(&block));
        Ok(true)
    }
}

/// The app's identity for the OS: the Windows AppUserModelID (toasts work unpackaged once it
/// is set) and, on Linux, the notification's app name. Same id as the macOS bundle.
#[cfg(not(target_os = "macos"))]
const APP_IDENTIFIER: &str = "com.blossomstack.horsie";

/// The `userInfo` of a notification, carried in GPUI's notification tag (the only field that
/// comes back on a click) as `{"info": [[key, value], …]}`. The tag is deterministic. On
/// Windows a repeat for the same space, session, request and event replaces the earlier toast
/// (GPUI keeps every live toast by tag, so unique tags would pile up). On Linux GPUI doesn't
/// send the tag to the notification server, so repeats don't replace there, and each shown
/// notification holds a thread and a D-Bus connection until it closes (tracked on
/// #HorsieDev/213).
#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn encode_click_tag(user_info: &[(String, String)]) -> String {
    serde_json::json!({ "info": user_info }).to_string()
}

#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn decode_click_tag(tag: &str) -> NotificationClickTarget {
    let pairs: Vec<(String, String)> = serde_json::from_str::<serde_json::Value>(tag)
        .ok()
        .and_then(|v| serde_json::from_value(v.get("info")?.clone()).ok())
        .unwrap_or_default();
    parse_click_target(&pairs)
}

/// Linux (XDG notifications over D-Bus, via `notify-rust`) and Windows (toasts) through GPUI's
/// system notification API (#HorsieDev/213). Clicks come back on GPUI's main thread.
#[cfg(not(target_os = "macos"))]
mod desktop {
    use super::{APP_IDENTIFIER, FormattedNotification, NotificationClickTarget};
    use futures::channel::mpsc as futures_mpsc;
    use gpui::{App, SystemNotification};

    pub fn init(cx: &App) -> futures_mpsc::UnboundedReceiver<NotificationClickTarget> {
        let (tx, rx) = futures_mpsc::unbounded();
        cx.set_app_identity(APP_IDENTIFIER, "Horsie");
        cx.on_system_notification_response(move |response, _cx| {
            let _ = tx.unbounded_send(super::decode_click_tag(&response.tag));
        });
        tracing::info!(
            os = std::env::consts::OS,
            "desktop notifications: using the system notification service"
        );
        rx
    }

    /// Hands the notification to the OS. Delivery itself is asynchronous; a missing
    /// notification daemon (Linux) is logged by GPUI, not reported here.
    pub fn deliver(formatted: &FormattedNotification, cx: &App) -> Result<bool, String> {
        cx.show_system_notification(SystemNotification {
            tag: super::encode_click_tag(&formatted.user_info).into(),
            title: formatted.title.clone().into(),
            body: formatted.body.clone().into(),
            actions: Vec::new(),
        });
        Ok(true)
    }
}

/// Returns `true` when native desktop notifications are supported in the current runtime
/// (macOS inside a `.app` bundle with a bundle identifier; always on Linux and Windows).
pub fn is_native_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_bundled_app()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Returns `true` when the desktop application is currently the active frontmost app.
/// Off macOS the caller checks the window's own activation instead.
pub fn is_app_active() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_app_active()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Initializes native desktop notification handling and returns a stream of click targets.
/// Safe to call in unbundled CLI binaries and tests (no-op).
pub fn init_desktop_notifications(
    #[cfg_attr(target_os = "macos", allow(unused_variables))] cx: &gpui::App,
) -> futures_mpsc::UnboundedReceiver<NotificationClickTarget> {
    #[cfg(target_os = "macos")]
    {
        macos::init()
    }
    #[cfg(not(target_os = "macos"))]
    {
        desktop::init(cx)
    }
}

/// Politely requests OS notification authorization without blocking startup.
/// Safe to call in unbundled CLI binaries and tests (no-op).
pub fn request_notification_authorization() {
    // Linux and Windows don't ask for permission.
    #[cfg(target_os = "macos")]
    macos::request_authorization();
}

/// Delivers a formatted notification to the OS notification center.
/// Returns `Ok(true)` if handed to the OS, `Ok(false)` if gracefully skipped (unbundled/unsupported).
pub fn deliver_native_notification(
    formatted: &FormattedNotification,
    #[cfg_attr(target_os = "macos", allow(unused_variables))] cx: &gpui::App,
) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        macos::deliver(formatted)
    }
    #[cfg(not(target_os = "macos"))]
    {
        desktop::deliver(formatted, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload(event_type: &str, title: &str, body: &str) -> NotificationPayload {
        NotificationPayload {
            event_type: event_type.to_string(),
            severity: "urgent".to_string(),
            space_id: Some("sp-1".to_string()),
            space_name: Some("HorsieDev".to_string()),
            session_id: Some("sess-42".to_string()),
            request_id: Some("req-7".to_string()),
            title: title.to_string(),
            body: body.to_string(),
            timestamp: "2026-12-27T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn formats_space_name_event_kind_and_user_info() {
        let payload = sample_payload(
            "session_waiting_for_input",
            "Approval needed: Deploy script",
            "Waiting for approval: `bash` (requires confirmation)\nrm -rf build",
        );
        let formatted = format_notification(&payload);
        assert_eq!(formatted.title, "HorsieDev — Approval needed");
        assert!(formatted.body.contains("Deploy script"));
        assert!(formatted.body.contains("Waiting for approval"));
        assert_eq!(formatted.thread_id.as_deref(), Some("sess-42"));

        let parsed = parse_click_target(&formatted.user_info);
        assert_eq!(parsed.space_id.as_deref(), Some("sp-1"));
        assert_eq!(parsed.session_id.as_deref(), Some("sess-42"));
        assert_eq!(parsed.request_id.as_deref(), Some("req-7"));
        assert_eq!(parsed.event_type.as_deref(), Some("session_waiting_for_input"));
        assert!(parsed.has_navigation_target());
    }

    #[test]
    fn formats_session_finished_without_duplicating_title() {
        let mut payload = sample_payload(
            "session_finished",
            "Session finished: Refactor router",
            "Session 'Refactor router' completed its turn.",
        );
        payload.request_id = None;
        let formatted = format_notification(&payload);
        assert_eq!(formatted.title, "HorsieDev — Session finished");
        assert_eq!(
            formatted.body,
            "Session 'Refactor router' completed its turn."
        );
        let parsed = parse_click_target(&formatted.user_info);
        assert_eq!(parsed.request_id, None);
    }

    #[test]
    fn formats_fallback_title_when_space_name_missing() {
        let mut payload = sample_payload(
            "session_failed",
            "Session failed: Nightly run",
            "Provider timed out",
        );
        payload.space_name = None;
        let formatted = format_notification(&payload);
        assert_eq!(formatted.title, "Horsie — Session failed");
        assert_eq!(formatted.body, "Nightly run: Provider timed out");
    }

    #[test]
    fn suppression_only_blocks_frontmost_exact_session() {
        let payload = sample_payload("session_failed", "Session failed: S1", "boom");

        // Frontmost + viewing chat + exact same session -> suppressed
        assert!(should_suppress_notification(
            &payload,
            &ActiveDesktopContext {
                app_is_frontmost: true,
                viewing_chat: true,
                active_space_id: "sp-1",
                active_session_id: Some("sess-42"),
            }
        ));

        // Background app -> NOT suppressed
        assert!(!should_suppress_notification(
            &payload,
            &ActiveDesktopContext {
                app_is_frontmost: false,
                viewing_chat: true,
                active_space_id: "sp-1",
                active_session_id: Some("sess-42"),
            }
        ));

        // Frontmost + viewing different session -> NOT suppressed
        assert!(!should_suppress_notification(
            &payload,
            &ActiveDesktopContext {
                app_is_frontmost: true,
                viewing_chat: true,
                active_space_id: "sp-1",
                active_session_id: Some("sess-other"),
            }
        ));

        // Frontmost + viewing Settings/Issues (not chat) -> NOT suppressed
        assert!(!should_suppress_notification(
            &payload,
            &ActiveDesktopContext {
                app_is_frontmost: true,
                viewing_chat: false,
                active_space_id: "sp-1",
                active_session_id: Some("sess-42"),
            }
        ));

        // Test notification -> NEVER suppressed even when frontmost
        let test_payload = sample_payload("test", "Horsie Test Notification", "Hello");
        assert!(!should_suppress_notification(
            &test_payload,
            &ActiveDesktopContext {
                app_is_frontmost: true,
                viewing_chat: true,
                active_space_id: "sp-1",
                active_session_id: Some("sess-42"),
            }
        ));
    }

    #[test]
    fn parse_click_target_ignores_blank_values() {
        let parsed = parse_click_target(&[
            ("space_id".to_string(), "  ".to_string()),
            ("session_id".to_string(), "sess-9".to_string()),
        ]);
        assert_eq!(parsed.space_id, None);
        assert_eq!(parsed.session_id.as_deref(), Some("sess-9"));
        assert!(parsed.has_navigation_target());

        let empty = parse_click_target(&[]);
        assert!(!empty.has_navigation_target());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unbundled_test_process_never_panics() {
        assert!(!is_native_supported());
        let _rx = macos::init();
        request_notification_authorization();
        let payload = sample_payload("test", "Test", "Hello from cargo test");
        let formatted = format_notification(&payload);
        let delivered = macos::deliver(&formatted).expect("should not error");
        assert!(!delivered);
    }

    /// Off macOS the click target travels in GPUI's notification tag (#HorsieDev/213).
    #[test]
    fn click_tag_round_trips_the_click_target() {
        let payload = sample_payload("session_failed", "Session failed: S1", "boom");
        let formatted = format_notification(&payload);
        let tag = encode_click_tag(&formatted.user_info);
        let finished = format_notification(&sample_payload("session_finished", "S1", "done"));
        assert_eq!(tag, encode_click_tag(&formatted.user_info), "repeats replace");
        assert_ne!(tag, encode_click_tag(&finished.user_info), "other events don't");

        let target = decode_click_tag(&tag);
        assert_eq!(target, parse_click_target(&formatted.user_info));
        assert_eq!(target.session_id.as_deref(), Some("sess-42"));
        assert_eq!(target.space_id.as_deref(), Some("sp-1"));

        assert!(!decode_click_tag("").has_navigation_target());
        assert!(!decode_click_tag("{\"id\":1}").has_navigation_target());
        assert!(!decode_click_tag("not json").has_navigation_target());
    }
}
