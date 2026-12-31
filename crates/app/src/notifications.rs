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
/// is set). Same id as the macOS bundle.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const APP_IDENTIFIER: &str = "com.blossomstack.horsie";

/// The `userInfo` of a notification as a deterministic tag, `{"info": [[key, value], …]}`, so a
/// repeat for the same space, session, request and event replaces the earlier notification.
/// On Windows it is GPUI's notification tag (the only field that comes back on a click; GPUI
/// keeps every live toast by tag, so unique tags would pile up). On Linux it keys our own
/// `replaces_id` map (#HorsieDev/216).
#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn encode_click_tag(user_info: &[(String, String)]) -> String {
    serde_json::json!({ "info": user_info }).to_string()
}

#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(any(target_os = "macos", target_os = "linux"), allow(dead_code))]
fn decode_click_tag(tag: &str) -> NotificationClickTarget {
    let pairs: Vec<(String, String)> = serde_json::from_str::<serde_json::Value>(tag)
        .ok()
        .and_then(|v| serde_json::from_value(v.get("info")?.clone()).ok())
        .unwrap_or_default();
    parse_click_target(&pairs)
}

/// Windows (toasts) through GPUI's system notification API (#HorsieDev/213). Clicks come back
/// on GPUI's main thread. Linux uses [`linux`] instead (#HorsieDev/216).
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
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

/// The notifications we have on screen on Linux (#HorsieDev/216), keyed by our tag
/// ([`encode_click_tag`]): the server's id for each, so a repeat is sent with that
/// `replaces_id`, the `userInfo` a click on that id opens, and, per session, the order they
/// were shown in, so the oldest can be closed once a session has more than `cap`, and the
/// oldest overall once more than `max_total` are live (servers that keep notifications in a
/// tray may never report them closed, so the map stays bounded). Pure bookkeeping (no D-Bus),
/// so it is unit-tested on every OS.
#[cfg(any(target_os = "linux", test))]
mod live {
    use std::collections::{HashMap, VecDeque};

    struct Entry {
        id: u32,
        group: String,
        seq: u64,
        user_info: Vec<(String, String)>,
    }

    pub struct LiveNotifications {
        by_tag: HashMap<String, Entry>,
        tag_by_id: HashMap<u32, String>,
        /// Tags per group (session, else space), oldest first.
        order: HashMap<String, VecDeque<String>>,
        next_seq: u64,
        cap: Option<usize>,
        max_total: usize,
    }

    impl LiveNotifications {
        /// `cap`: the most live notifications per group (`None`: no per-group cap);
        /// `max_total`: the most overall.
        pub fn new(cap: Option<usize>, max_total: usize) -> Self {
            Self {
                by_tag: HashMap::new(),
                tag_by_id: HashMap::new(),
                order: HashMap::new(),
                next_seq: 0,
                cap: cap.map(|c| c.max(1)),
                max_total: max_total.max(1),
            }
        }

        /// The notification server went away or was replaced: its ids mean nothing now.
        pub fn clear(&mut self) {
            self.by_tag.clear();
            self.tag_by_id.clear();
            self.order.clear();
        }

        /// The id to send as `replaces_id` for `tag` (0, a new notification, if none is live).
        pub fn replaces_id(&self, tag: &str) -> u32 {
            self.by_tag.get(tag).map_or(0, |e| e.id)
        }

        /// Records that the server shows `tag` as `id` (the same id when it replaced, a new one
        /// when the old one had gone). Returns the ids to close because `group` is over the cap.
        pub fn shown(
            &mut self,
            tag: String,
            group: String,
            id: u32,
            user_info: Vec<(String, String)>,
        ) -> Vec<u32> {
            self.forget(&tag);
            // The server reuses an id only for the notification it replaced; if another tag
            // still claims it, that notification is gone.
            if let Some(other) = self.tag_by_id.get(&id).cloned() {
                self.forget(&other);
            }
            self.tag_by_id.insert(id, tag.clone());
            let queue = self.order.entry(group.clone()).or_default();
            queue.push_back(tag.clone());
            self.next_seq += 1;
            self.by_tag.insert(
                tag,
                Entry {
                    id,
                    group: group.clone(),
                    seq: self.next_seq,
                    user_info,
                },
            );

            let mut evicted = Vec::new();
            if let Some(cap) = self.cap {
                while self.order.get(&group).is_some_and(|q| q.len() > cap) {
                    let Some(oldest) = self.order.get(&group).and_then(|q| q.front().cloned())
                    else {
                        break;
                    };
                    if let Some(entry) = self.forget(&oldest) {
                        evicted.push(entry.id);
                    }
                }
            }
            while self.by_tag.len() > self.max_total {
                let Some(oldest) = self
                    .by_tag
                    .iter()
                    .min_by_key(|(_, e)| e.seq)
                    .map(|(t, _)| t.clone())
                else {
                    break;
                };
                if let Some(entry) = self.forget(&oldest) {
                    evicted.push(entry.id);
                }
            }
            evicted
        }

        /// The server closed `id` (expired, dismissed, clicked, or closed by us).
        pub fn closed(&mut self, id: u32) {
            if let Some(tag) = self.tag_by_id.get(&id).cloned() {
                self.forget(&tag);
            }
        }

        /// The `userInfo` of our live notification `id`; `None` for other apps' ids.
        pub fn user_info(&self, id: u32) -> Option<&[(String, String)]> {
            let tag = self.tag_by_id.get(&id)?;
            self.by_tag.get(tag).map(|e| e.user_info.as_slice())
        }

        #[cfg(test)]
        pub fn len(&self) -> usize {
            debug_assert_eq!(self.by_tag.len(), self.tag_by_id.len());
            debug_assert_eq!(
                self.by_tag.len(),
                self.order.values().map(VecDeque::len).sum::<usize>()
            );
            self.by_tag.len()
        }

        fn forget(&mut self, tag: &str) -> Option<Entry> {
            let entry = self.by_tag.remove(tag)?;
            if self.tag_by_id.get(&entry.id).is_some_and(|t| t == tag) {
                self.tag_by_id.remove(&entry.id);
            }
            if let Some(queue) = self.order.get_mut(&entry.group) {
                queue.retain(|t| t != tag);
                if queue.is_empty() {
                    self.order.remove(&entry.group);
                }
            }
            Some(entry)
        }
    }
}

/// Linux: XDG notifications over D-Bus (#HorsieDev/216). GPUI's backend opens a thread and a
/// D-Bus connection per notification, each blocked until the notification closes, and never
/// replaces. Here one background thread owns one session-bus connection: repeats replace via
/// `replaces_id` ([`live::LiveNotifications`]), each session keeps at most
/// [`linux::MAX_LIVE_PER_SESSION`] on screen, and a single `ActionInvoked`/`NotificationClosed`
/// listener routes clicks to the click channel, which GPUI's main thread reads. Only signals
/// from the current owner of `org.freedesktop.Notifications` count, and the id map is dropped
/// when that owner changes (daemon restart). Every call has a timeout and keeps reading
/// signals while it waits, so a busy or hung server can't stall the thread. No session bus, or
/// the connection drops: logged once, retried with backoff, and `deliver` reports `Ok(false)`
/// meanwhile. No notification daemon (neither running nor D-Bus-activatable): logged once per
/// outage, and `deliver` reports `Ok(false)`.
#[cfg(target_os = "linux")]
mod linux {
    use super::live::LiveNotifications;
    use super::{FormattedNotification, NotificationClickTarget, encode_click_tag};
    use futures::FutureExt as _;
    use futures::StreamExt as _;
    use futures::channel::{mpsc as futures_mpsc, oneshot};
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::sync::mpsc;
    use zbus::message::Type as MessageType;
    use zbus::{Connection, MatchRule, Message, MessageStream};

    const BUS_NAME: &str = "org.freedesktop.Notifications";
    const OBJECT_PATH: &str = "/org/freedesktop/Notifications";
    const INTERFACE: &str = "org.freedesktop.Notifications";
    const DBUS_NAME: &str = "org.freedesktop.DBus";
    const DBUS_PATH: &str = "/org/freedesktop/DBus";
    /// The action a click on the notification body invokes.
    const DEFAULT_ACTION: &str = "default";
    const APP_NAME: &str = "Horsie";
    /// The `desktop-entry` hint: the basename of the `.desktop` file Linux packages install.
    const DESKTOP_ENTRY: &str = "com.blossomstack.horsie";
    /// Most notifications on screen per session; showing one more closes the oldest.
    pub const MAX_LIVE_PER_SESSION: Option<usize> = Some(3);
    /// Most notifications on screen overall.
    pub const MAX_LIVE_TOTAL: usize = 32;
    /// Bounds every D-Bus call (zbus has no default), so a hung server can't stall the thread.
    const METHOD_TIMEOUT: Duration = Duration::from_secs(5);
    const RECONNECT_MIN: Duration = Duration::from_secs(1);
    const RECONNECT_MAX: Duration = Duration::from_secs(60);

    struct Request {
        formatted: FormattedNotification,
        /// This send's own result, for the Settings test button.
        reply: Option<oneshot::Sender<Result<bool, String>>>,
    }

    static SHOW_TX: OnceLock<mpsc::UnboundedSender<Request>> = OnceLock::new();
    /// Whether a notification server is running or D-Bus-activatable, as last seen by the
    /// notifications thread (probed when it connects, then kept up to date).
    static DAEMON_OK: AtomicBool = AtomicBool::new(false);

    pub fn init() -> futures_mpsc::UnboundedReceiver<NotificationClickTarget> {
        let (click_tx, click_rx) = futures_mpsc::unbounded();
        let (show_tx, show_rx) = mpsc::unbounded_channel::<Request>();
        if SHOW_TX.set(show_tx).is_err() {
            tracing::warn!("desktop notifications already initialized");
            return click_rx;
        }
        let spawned = std::thread::Builder::new()
            .name("notifications".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        tracing::warn!(error = %err, "desktop notifications off: no runtime");
                        return;
                    }
                };
                runtime.block_on(run(show_rx, click_tx));
            });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "desktop notifications off: no thread");
        }
        click_rx
    }

    /// Queues the notification for the notifications thread. `Ok(false)` when there is no
    /// session bus or no notification server, as that thread last saw it.
    pub fn deliver(formatted: &FormattedNotification) -> Result<bool, String> {
        let Some(tx) = SHOW_TX.get() else {
            return Ok(false);
        };
        let request = Request {
            formatted: formatted.clone(),
            reply: None,
        };
        Ok(tx.send(request).is_ok() && DAEMON_OK.load(Ordering::Relaxed))
    }

    /// Like [`deliver`], but resolves with this send's own result once the server answered:
    /// `Ok(true)` shown, `Ok(false)` no session bus or no notification server, `Err` otherwise.
    /// The caller bounds the wait (calls time out after [`METHOD_TIMEOUT`] each, but requests
    /// queued ahead of this one may take their turn first).
    pub fn deliver_with_reply(
        formatted: &FormattedNotification,
    ) -> impl Future<Output = Result<bool, String>> + Unpin + use<> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if let Some(tx) = SHOW_TX.get() {
            let _ = tx.send(Request {
                formatted: formatted.clone(),
                reply: Some(reply_tx),
            });
        }
        // A dropped request (no thread, or waiting to reconnect) cancels the reply.
        reply_rx.map(|reply| reply.unwrap_or(Ok(false)))
    }

    async fn run(
        mut show_rx: mpsc::UnboundedReceiver<Request>,
        click_tx: futures_mpsc::UnboundedSender<NotificationClickTarget>,
    ) {
        let mut backoff = RECONNECT_MIN;
        let mut logged_no_bus = false;
        loop {
            match Notifier::connect(MAX_LIVE_PER_SESSION, MAX_LIVE_TOTAL).await {
                Ok(mut notifier) => {
                    backoff = RECONNECT_MIN;
                    logged_no_bus = false;
                    DAEMON_OK.store(notifier.daemon_available(), Ordering::Relaxed);
                    tracing::info!(
                        daemon = notifier.daemon_available(),
                        "desktop notifications: XDG notifications over one D-Bus session connection"
                    );
                    if !serve(&mut notifier, &mut show_rx, &click_tx).await {
                        return;
                    }
                    tracing::warn!("desktop notifications: D-Bus connection closed, reconnecting");
                }
                Err(err) if logged_no_bus => {
                    tracing::debug!(error = %err, "desktop notifications: no D-Bus session bus");
                }
                Err(err) => {
                    logged_no_bus = true;
                    tracing::warn!(
                        error = %err,
                        "desktop notifications off until a D-Bus session bus is reachable"
                    );
                }
            }
            DAEMON_OK.store(false, Ordering::Relaxed);
            // Requests that arrive while waiting are dropped (reported as not shown).
            let wait = tokio::time::sleep(backoff);
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    _ = &mut wait => break,
                    request = show_rx.recv() => match request {
                        None => return,
                        Some(request) => {
                            if let Some(reply) = request.reply {
                                let _ = reply.send(Ok(false));
                            }
                        }
                    },
                }
            }
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    }

    enum Wake {
        Show(Option<Request>),
        Signal(bool),
    }

    /// The bus answered that nobody provides `org.freedesktop.Notifications`.
    fn no_server(err: &zbus::Error) -> bool {
        const SERVICE_UNKNOWN: &str = "org.freedesktop.DBus.Error.ServiceUnknown";
        match err {
            zbus::Error::MethodError(name, _, _) => name.as_str() == SERVICE_UNKNOWN,
            zbus::Error::FDO(err) => matches!(**err, zbus::fdo::Error::ServiceUnknown(_)),
            _ => false,
        }
    }

    /// Serves requests and signals on one connection. `true` when the connection closed,
    /// `false` when the app dropped the request channel.
    async fn serve(
        notifier: &mut Notifier,
        show_rx: &mut mpsc::UnboundedReceiver<Request>,
        click_tx: &futures_mpsc::UnboundedSender<NotificationClickTarget>,
    ) -> bool {
        let mut warned = false;
        loop {
            let wake = tokio::select! {
                request = show_rx.recv() => Wake::Show(request),
                alive = notifier.next_signal() => Wake::Signal(alive),
            };
            match wake {
                Wake::Show(None) => return false,
                Wake::Show(Some(request)) => {
                    let result = match notifier.show(&request.formatted).await {
                        Ok(_) => {
                            warned = false;
                            Ok(true)
                        }
                        Err(err) => {
                            if warned {
                                tracing::debug!(error = %err, "desktop notification not shown");
                            } else {
                                warned = true;
                                tracing::warn!(
                                    error = %err,
                                    "desktop notification not shown (is a notification daemon running?)"
                                );
                            }
                            if no_server(&err) {
                                Ok(false)
                            } else {
                                Err(err.to_string())
                            }
                        }
                    };
                    if let Some(reply) = request.reply {
                        let _ = reply.send(result);
                    }
                }
                Wake::Signal(true) => {}
                Wake::Signal(false) => return true,
            }
            DAEMON_OK.store(notifier.daemon_available(), Ordering::Relaxed);
            for target in notifier.take_clicks() {
                let _ = click_tx.unbounded_send(target);
            }
        }
    }

    /// One session-bus connection and what's live on it.
    pub struct Notifier {
        conn: Connection,
        live: LiveNotifications,
        /// `ActionInvoked` / `NotificationClosed` from anyone; filtered on `owner`.
        signals: MessageStream,
        /// `NameOwnerChanged` for the notification server's name.
        owner_changes: MessageStream,
        /// The unique name of the notification server, once known.
        owner: Option<String>,
        /// Whether the bus can start a notification server on demand (a `.service` file).
        activatable: bool,
        /// Whether a server is running or activatable and the last `Notify` didn't fail.
        available: bool,
        /// Signals read while a call was pending, in arrival order (`true`: owner change).
        pending: Vec<(bool, Message)>,
        clicks: Vec<NotificationClickTarget>,
    }

    impl Notifier {
        /// Connects, subscribes to the server's signals and probes for a server. The rules
        /// don't name the server's unique name, so they work before a D-Bus-activated daemon
        /// has started.
        pub async fn connect(cap: Option<usize>, max_total: usize) -> zbus::Result<Self> {
            let conn = zbus::connection::Builder::session()
                .method_timeout(METHOD_TIMEOUT)
                .build()
                .await?;
            let rule = MatchRule::builder()
                .msg_type(MessageType::Signal)
                .interface(INTERFACE)
                .path(OBJECT_PATH)
                .build()?;
            let signals = MessageStream::for_match_rule(rule, &conn, None).await?;
            let rule = MatchRule::builder()
                .msg_type(MessageType::Signal)
                .sender(DBUS_NAME)
                .interface(DBUS_NAME)
                .member("NameOwnerChanged")
                .arg(0, BUS_NAME)
                .build()?;
            let owner_changes = MessageStream::for_match_rule(rule, &conn, None).await?;
            let mut this = Self {
                conn,
                live: LiveNotifications::new(cap, max_total),
                signals,
                owner_changes,
                owner: None,
                activatable: false,
                available: false,
                pending: Vec::new(),
                clicks: Vec::new(),
            };
            this.owner = this.name_owner().await;
            this.activatable = this
                .call(DBUS_NAME, DBUS_PATH, DBUS_NAME, "ListActivatableNames", &())
                .await
                .and_then(|reply| reply.body().deserialize::<Vec<String>>())
                .is_ok_and(|names| names.iter().any(|n| n == BUS_NAME));
            this.available = this.owner.is_some() || this.activatable;
            Ok(this)
        }

        /// Whether a notification server is running or can be started, and the last
        /// notification didn't fail.
        pub fn daemon_available(&self) -> bool {
            self.available
        }

        /// Calls a method and keeps reading the signal streams while it is pending: a full
        /// stream queue would stop the connection reading, and the reply would never arrive.
        /// What arrived meanwhile, and anything already queued, is handled once it returns, so
        /// signals the server sent before the reply (e.g. the close of an id it has just
        /// reused) are handled before the caller records the reply.
        async fn call<B>(
            &mut self,
            destination: &str,
            path: &str,
            interface: &str,
            method: &str,
            body: &B,
        ) -> zbus::Result<Message>
        where
            B: serde::Serialize + zbus::DynamicType,
        {
            let reply = {
                let call =
                    self.conn
                        .call_method(Some(destination), path, Some(interface), method, body);
                tokio::pin!(call);
                loop {
                    tokio::select! {
                        biased;
                        reply = &mut call => break reply,
                        Some(msg) = self.owner_changes.next() => {
                            if let Ok(msg) = msg {
                                self.pending.push((true, msg));
                            }
                        }
                        Some(msg) = self.signals.next() => {
                            if let Ok(msg) = msg {
                                self.pending.push((false, msg));
                            }
                        }
                    }
                }
            };
            self.handle_queued_signals();
            reply
        }

        /// The unique name owning `org.freedesktop.Notifications`, if a server is running.
        async fn name_owner(&mut self) -> Option<String> {
            self.call(DBUS_NAME, DBUS_PATH, DBUS_NAME, "GetNameOwner", &(BUS_NAME,))
                .await
                .ok()?
                .body()
                .deserialize::<String>()
                .ok()
        }

        /// Waits for and handles the next signal. `false` once the connection is gone.
        pub async fn next_signal(&mut self) -> bool {
            let (msg, owner_change) = tokio::select! {
                msg = self.signals.next() => (msg, false),
                msg = self.owner_changes.next() => (msg, true),
            };
            match msg {
                Some(Ok(msg)) if owner_change => self.on_owner_changed(&msg),
                Some(Ok(msg)) => self.on_signal(&msg),
                Some(Err(err)) => tracing::debug!(error = %err, "notification signal"),
                None => return false,
            }
            true
        }

        /// Click targets seen since the last call.
        pub fn take_clicks(&mut self) -> Vec<NotificationClickTarget> {
            std::mem::take(&mut self.clicks)
        }

        /// Handles the signals read during a call, then those already queued, without waiting.
        fn handle_queued_signals(&mut self) {
            for (owner_change, msg) in std::mem::take(&mut self.pending) {
                if owner_change {
                    self.on_owner_changed(&msg);
                } else {
                    self.on_signal(&msg);
                }
            }
            while let Some(Some(msg)) = self.owner_changes.next().now_or_never() {
                if let Ok(msg) = msg {
                    self.on_owner_changed(&msg);
                }
            }
            while let Some(Some(msg)) = self.signals.next().now_or_never() {
                if let Ok(msg) = msg {
                    self.on_signal(&msg);
                }
            }
        }

        /// Shows `formatted`, replacing the live one with the same tag. Returns the server's id.
        pub async fn show(&mut self, formatted: &FormattedNotification) -> zbus::Result<u32> {
            let tag = encode_click_tag(&formatted.user_info);
            let replaces_id = self.live.replaces_id(&tag);
            let mut hints: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
            hints.insert("desktop-entry", zbus::Variant::Str(DESKTOP_ENTRY.into()));
            let body = (
                APP_NAME,
                replaces_id,
                "",
                formatted.title.as_str(),
                formatted.body.as_str(),
                vec![DEFAULT_ACTION, "Open"],
                hints,
                -1i32,
            );
            // `call` handles the signals that came before the reply, e.g. the close of the id
            // the server has just reused, so they can't make us forget the new one.
            let id = match self
                .call(BUS_NAME, OBJECT_PATH, INTERFACE, "Notify", &body)
                .await
                .and_then(|reply| reply.body().deserialize::<u32>())
            {
                Ok(id) => id,
                Err(err) => {
                    // No server, or a hung one (timeout): report it as unavailable until a
                    // send succeeds or the server's owner changes.
                    self.available = false;
                    return Err(err);
                }
            };
            self.available = true;
            if self.owner.is_none() {
                self.owner = self.name_owner().await;
            }
            let group = formatted.thread_id.clone().unwrap_or_default();
            for old in self
                .live
                .shown(tag, group, id, formatted.user_info.clone())
            {
                self.close(old).await;
            }
            Ok(id)
        }

        async fn close(&mut self, id: u32) {
            if let Err(err) = self
                .call(BUS_NAME, OBJECT_PATH, INTERFACE, "CloseNotification", &(id,))
                .await
            {
                tracing::debug!(id, error = %err, "closing an older notification");
            }
        }

        /// A click on one of ours queues its target; a close forgets it. Any peer on the bus
        /// can send these signals, so only the notification server's count.
        fn on_signal(&mut self, msg: &Message) {
            let header = msg.header();
            let from_server = header
                .sender()
                .is_some_and(|s| self.owner.as_deref() == Some(s.as_str()));
            if !from_server {
                return;
            }
            match header.member().map(|m| m.as_str()) {
                Some("ActionInvoked") => {
                    if let Ok((id, action)) = msg.body().deserialize::<(u32, String)>()
                        && action == DEFAULT_ACTION
                        && let Some(info) = self.live.user_info(id)
                    {
                        self.clicks.push(super::parse_click_target(info));
                    }
                }
                Some("NotificationClosed") => {
                    if let Ok((id, _reason)) = msg.body().deserialize::<(u32, u32)>() {
                        self.live.closed(id);
                    }
                }
                _ => {}
            }
        }

        /// The notification server started, quit or was replaced: the old ids are void.
        fn on_owner_changed(&mut self, msg: &Message) {
            let Ok((_name, _old, new)) = msg.body().deserialize::<(String, String, String)>()
            else {
                return;
            };
            let new = (!new.is_empty()).then_some(new);
            if new != self.owner {
                tracing::debug!(owner = ?new, "notification server changed");
                self.live.clear();
                self.available = new.is_some() || self.activatable;
                self.owner = new;
            }
        }

        #[cfg(test)]
        pub fn live_count(&self) -> usize {
            self.live.len()
        }
    }
}

/// Linux: delivers like [`deliver_native_notification`], and resolves with this send's own
/// result once the notification server has answered (for the Settings test button). The
/// caller bounds the wait.
#[cfg(target_os = "linux")]
pub fn deliver_native_notification_with_reply(
    formatted: &FormattedNotification,
) -> impl std::future::Future<Output = Result<bool, String>> + Unpin + use<> {
    linux::deliver_with_reply(formatted)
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
    #[cfg(target_os = "linux")]
    {
        let _ = cx;
        linux::init()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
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
    #[cfg(target_os = "linux")]
    {
        let _ = cx;
        linux::deliver(formatted)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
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

    fn info(session: &str, event: &str) -> Vec<(String, String)> {
        vec![
            (USER_INFO_SESSION_ID.to_string(), session.to_string()),
            (USER_INFO_EVENT_TYPE.to_string(), event.to_string()),
        ]
    }

    /// Shows `(session, event)` as the server would, returning (replaces_id sent, evicted ids).
    fn show(
        live: &mut live::LiveNotifications,
        session: &str,
        event: &str,
        server_id: u32,
    ) -> (u32, Vec<u32>) {
        let user_info = info(session, event);
        let tag = encode_click_tag(&user_info);
        let replaces = live.replaces_id(&tag);
        let evicted = live.shown(tag, session.to_string(), server_id, user_info);
        (replaces, evicted)
    }

    /// Linux (#HorsieDev/216): a repeat with the same tag is sent with the live id as
    /// `replaces_id`, so it replaces instead of stacking; other tags get new notifications.
    #[test]
    fn live_notifications_replace_by_tag() {
        let mut live = live::LiveNotifications::new(None, 8);
        assert_eq!(show(&mut live, "s1", "session_failed", 7), (0, vec![]));
        assert_eq!(show(&mut live, "s1", "session_failed", 7), (7, vec![]));
        assert_eq!(live.len(), 1);
        assert_eq!(show(&mut live, "s1", "session_finished", 8), (0, vec![]));
        assert_eq!(show(&mut live, "s2", "session_failed", 9), (0, vec![]));
        assert_eq!(live.len(), 3);

        // A click on id 7 opens session s1; ids that aren't ours (other apps) are ignored.
        let target = parse_click_target(live.user_info(7).expect("ours"));
        assert_eq!(target.session_id.as_deref(), Some("s1"));
        assert_eq!(target.event_type.as_deref(), Some("session_failed"));
        assert!(live.user_info(1234).is_none());
    }

    #[test]
    fn live_notifications_forget_closed_and_follow_new_server_ids() {
        let mut live = live::LiveNotifications::new(None, 8);
        show(&mut live, "s1", "session_failed", 7);

        // Dismissed: the next repeat is a new notification.
        live.closed(7);
        assert_eq!(live.len(), 0);
        assert!(live.user_info(7).is_none());
        assert_eq!(show(&mut live, "s1", "session_failed", 8), (0, vec![]));

        // The server may answer a replace with a new id (the old one had gone).
        assert_eq!(show(&mut live, "s1", "session_failed", 11), (8, vec![]));
        assert_eq!(live.len(), 1);
        assert!(live.user_info(8).is_none());
        live.closed(8); // a late close for the old id doesn't drop the new one
        assert!(live.user_info(11).is_some());

        // The server reuses an id we still hold for another tag: that one is gone.
        show(&mut live, "s1", "session_finished", 11);
        assert_eq!(live.len(), 1);
        let target = parse_click_target(live.user_info(11).expect("ours"));
        assert_eq!(target.event_type.as_deref(), Some("session_finished"));
        live.closed(11);
        live.closed(999); // unknown ids are ignored
        assert_eq!(live.len(), 0);
    }

    #[test]
    fn live_notifications_cap_closes_oldest_per_session() {
        let mut live = live::LiveNotifications::new(Some(2), 8);
        assert_eq!(show(&mut live, "s1", "a", 1), (0, vec![]));
        assert_eq!(show(&mut live, "s1", "b", 2), (0, vec![]));
        assert_eq!(show(&mut live, "s2", "a", 3), (0, vec![]));
        // A third in s1 closes s1's oldest; s2 is untouched.
        assert_eq!(show(&mut live, "s1", "c", 4), (0, vec![1]));
        assert_eq!(live.len(), 3);
        // Replacing refreshes its place: "b" becomes the newest, so "c" goes next.
        assert_eq!(show(&mut live, "s1", "b", 2), (2, vec![]));
        assert_eq!(show(&mut live, "s1", "d", 5), (0, vec![4]));
        assert!(live.user_info(2).is_some() && live.user_info(5).is_some());
        assert!(live.user_info(4).is_none() && live.user_info(3).is_some());
        assert_eq!(live.len(), 3);

        // A cap of 0 still keeps the newest.
        let mut one = live::LiveNotifications::new(Some(0), 8);
        show(&mut one, "s1", "a", 1);
        assert_eq!(show(&mut one, "s1", "b", 2), (0, vec![1]));
        assert_eq!(one.len(), 1);
    }

    /// Servers that keep notifications in a tray may never report them closed, so the map is
    /// bounded overall too, and a new server (daemon restart) voids every id.
    #[test]
    fn live_notifications_total_cap_and_clear() {
        let mut live = live::LiveNotifications::new(None, 3);
        show(&mut live, "s1", "a", 1);
        show(&mut live, "s2", "a", 2);
        show(&mut live, "s3", "a", 3);
        // Replacing s1's makes it the newest, so s2's is the oldest overall.
        assert_eq!(show(&mut live, "s1", "a", 1), (1, vec![]));
        assert_eq!(show(&mut live, "s4", "a", 4), (0, vec![2]));
        assert_eq!(live.len(), 3);

        live.clear();
        assert_eq!(live.len(), 0);
        assert!(live.user_info(1).is_none());
        assert_eq!(show(&mut live, "s1", "a", 1), (0, vec![]));
    }

    /// Against a real session bus (#HorsieDev/216). Run by desktop-cross.yml under
    /// `dbus-run-session`: first with no notification daemon (`HORSIE_NOTIFY_IT=no-daemon`),
    /// then with `dunst` running (`HORSIE_NOTIFY_IT=daemon`) and started by D-Bus activation
    /// (`HORSIE_NOTIFY_IT=activation`); `dunstctl` counts, clicks and closes notifications.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a D-Bus session; run by desktop-cross.yml"]
    fn linux_session_bus_replaces_by_tag() {
        let mode = std::env::var("HORSIE_NOTIFY_IT").unwrap_or_default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut notifier = linux::Notifier::connect(Some(2), 8)
                .await
                .expect("session bus");
            let failed = format_notification(&sample_payload("session_failed", "S: x", "one"));
            let mut again = failed.clone();
            again.body = "two".to_string();
            let finished = format_notification(&sample_payload("session_finished", "S: x", "ok"));

            let dunstctl = |args: &'static [&'static str]| async move {
                let out = tokio::process::Command::new("dunstctl")
                    .args(args)
                    .output()
                    .await
                    .expect("dunstctl");
                assert!(out.status.success(), "dunstctl {args:?}: {}", out.status);
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };

            match mode.as_str() {
                "no-daemon" => {
                    assert!(!notifier.daemon_available(), "probed: no server");
                    let err = notifier.show(&failed).await.expect_err("no daemon");
                    eprintln!("no daemon: {err}");
                    assert_eq!(notifier.live_count(), 0);
                    assert!(!notifier.daemon_available());
                }
                // `daemon`: dunst already running. `activation`: not started; the bus starts
                // it from its `.service` file on the first `Notify`.
                "daemon" | "activation" => {
                    assert!(notifier.daemon_available(), "probed: running or activatable");
                    let first = notifier.show(&failed).await.expect("notify");
                    let second = notifier.show(&again).await.expect("replace");
                    eprintln!("same tag: first id {first}, second id {second}");
                    assert_eq!(first, second, "the server replaced the first notification");
                    assert_eq!(notifier.live_count(), 1);
                    let displayed = dunstctl(&["count", "displayed"]).await;
                    eprintln!("dunst displays {displayed}");
                    assert_eq!(displayed, "1", "one notification on screen, not two");

                    // Another peer's fake click is ignored; the server's own click (via
                    // dunstctl) opens the session, and its close forgets the notification.
                    let peer = zbus::Connection::session().await.expect("session bus");
                    peer.emit_signal(
                        None::<&str>,
                        "/org/freedesktop/Notifications",
                        "org.freedesktop.Notifications",
                        "ActionInvoked",
                        &(first, "default"),
                    )
                    .await
                    .expect("emit ActionInvoked");
                    dunstctl(&["action", "0"]).await;
                    dunstctl(&["close"]).await;
                    let mut clicks = Vec::new();
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while notifier.live_count() != 0 {
                            assert!(notifier.next_signal().await, "connection closed");
                            clicks.extend(notifier.take_clicks());
                        }
                    })
                    .await
                    .expect("click and close from the server within 10 s");
                    eprintln!("clicks: {clicks:?}");
                    assert_eq!(clicks.len(), 1, "only the server's click counts");
                    assert_eq!(clicks[0].session_id.as_deref(), Some("sess-42"));
                    assert_eq!(clicks[0].event_type.as_deref(), Some("session_failed"));

                    let other = notifier.show(&finished).await.expect("notify");
                    eprintln!("other tag: id {other}");
                    assert_ne!(other, first);
                    assert_eq!(notifier.live_count(), 1);
                }
                other => panic!("set HORSIE_NOTIFY_IT to no-daemon or daemon, not {other:?}"),
            }
        });
    }
}
