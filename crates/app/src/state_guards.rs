//! Small, pure state-machine guards used by the Desktop app.
//!
//! These types hold no GPUI handles, so the invariants they protect (no cross-bot form
//! writes, no stale async callbacks, no duplicate sends, attachments staged into the right
//! session) can be tested quickly and deterministically.

use std::collections::{HashMap, HashSet};

/// Monotonic token used to sequence async work.
///
/// Every new request (or server switch) bumps the token; a callback is only applied if the
/// token it captured is still the latest one. This drops results from superseded requests
/// that finish late, and from a server the app has already switched away from.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RequestSeq {
    latest: u64,
}

impl RequestSeq {
    /// Starts a new request and returns its token. Earlier tokens become stale.
    pub fn next(&mut self) -> u64 {
        self.latest = self.latest.wrapping_add(1);
        self.latest
    }

    /// The token of the most recent request.
    pub fn current(&self) -> u64 {
        self.latest
    }

    /// Returns `true` when `token` belongs to the most recent request.
    pub fn is_current(&self, token: u64) -> bool {
        self.latest == token
    }
}

/// Which surface is editing a bot's settings. The inline Bot view panel and the
/// `Settings → Bots` page share one set of form inputs, so the form must remember
/// which surface (and which bot) it was loaded for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotEditorSurface {
    /// The settings panel inside the Bot view (targets the active bot).
    Inline,
    /// `Settings → Bots` (targets the bot picked in that page).
    AppSettings,
}

/// The bot (and surface) the shared Bot Settings form inputs were last loaded for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotSettingsFormOwner {
    pub surface: BotEditorSurface,
    pub bot_id: String,
}

impl BotSettingsFormOwner {
    pub fn new(surface: BotEditorSurface, bot_id: impl Into<String>) -> Self {
        Self {
            surface,
            bot_id: bot_id.into(),
        }
    }
}

/// Returns `true` only when the form was loaded for exactly this surface and bot.
///
/// A save must be refused otherwise. Without this check, values loaded for bot A on
/// one surface could be written to bot B on the other.
pub fn bot_form_matches(
    owner: Option<&BotSettingsFormOwner>,
    surface: Option<BotEditorSurface>,
    target_bot_id: Option<&str>,
) -> bool {
    match (owner, surface, target_bot_id) {
        (Some(owner), Some(surface), Some(target)) => {
            owner.surface == surface && owner.bot_id == target
        }
        _ => false,
    }
}

/// Per-session "send in flight" guard, so pressing Enter twice can't post a message twice
/// while the first HTTP request is still pending.
///
/// Each send gets a ticket. The guard can also be force-cleared (reconnect, interrupt), so a
/// late completion only clears the guard if it still holds the same ticket; it never
/// releases a newer send's guard.
#[derive(Debug, Default, Clone)]
pub struct InFlightSends {
    sessions: HashMap<String, u64>,
    next_ticket: u64,
}

impl InFlightSends {
    /// Marks `session_id` as sending and returns its ticket, or `None` if a send is already
    /// in flight for that session.
    pub fn try_begin(&mut self, session_id: &str) -> Option<u64> {
        if self.sessions.contains_key(session_id) {
            return None;
        }
        self.next_ticket += 1;
        self.sessions.insert(session_id.to_string(), self.next_ticket);
        Some(self.next_ticket)
    }

    /// Clears the mark for `session_id` if it still belongs to `ticket` (success, failure,
    /// timeout, or dropped request).
    pub fn finish(&mut self, session_id: &str, ticket: u64) {
        if self.sessions.get(session_id) == Some(&ticket) {
            self.sessions.remove(session_id);
        }
    }

    /// Unconditionally clears the mark for one session (interrupt, session removed).
    pub fn clear_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
    }

    pub fn is_in_flight(&self, session_id: &str) -> bool {
        self.sessions.contains_key(session_id)
    }

    /// Clears every mark (any reconnect, including to the same server).
    pub fn clear(&mut self) {
        self.sessions.clear();
    }
}

/// Upper bound on a single send-message HTTP request. Without it, a half-open connection
/// (after laptop sleep or a Wi-Fi change) would hang forever and keep Send disabled.
pub const SEND_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs `fut` with a deadline. A timeout becomes an `Err` with a user-facing message, so
/// the caller takes its normal failure path (restore composer, re-enable Send).
pub async fn with_send_timeout<T, E: std::fmt::Display>(
    timeout: std::time::Duration,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "Send timed out after {}s; check your connection and try again.",
            timeout.as_secs()
        )),
    }
}

/// Where attachments chosen in an async file picker should be staged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentDestination {
    /// The composer is still showing the session the picker was opened for.
    ActiveComposer,
    /// The user switched sessions while the picker was open, so stage the files in the
    /// original session's saved draft instead.
    SessionDraft(String),
    /// The picker was opened with no session (or the server changed), so there is no safe target.
    Discard,
}

/// Decides where picked attachments go, based on the session that was active when the
/// picker opened (`origin`) and the session that is active now (`current`).
pub fn route_picked_attachments(
    origin: Option<&str>,
    current: Option<&str>,
    same_server: bool,
) -> AttachmentDestination {
    if !same_server {
        return AttachmentDestination::Discard;
    }
    match (origin, current) {
        (Some(o), Some(c)) if o == c => AttachmentDestination::ActiveComposer,
        (Some(o), _) => AttachmentDestination::SessionDraft(o.to_string()),
        (None, None) => AttachmentDestination::ActiveComposer,
        (None, Some(_)) => AttachmentDestination::Discard,
    }
}

/// Removes exactly the attachments that were sent (by id), keeping anything the user
/// staged while the send was in flight.
pub fn remove_sent_by_id<T>(pending: &mut Vec<T>, sent_ids: &HashSet<String>, id_of: impl Fn(&T) -> &str) {
    if sent_ids.is_empty() {
        return;
    }
    pending.retain(|item| !sent_ids.contains(id_of(item)));
}

/// Puts a prompt back after its submit failed, unless the server already sent a newer one.
///
/// Returns `true` when the prompt was restored.
pub fn restore_prompt_if_vacant<T>(slot: &mut Option<T>, prompt: T) -> bool {
    if slot.is_some() {
        return false;
    }
    *slot = Some(prompt);
    true
}

/// Caches server-side upload ids for staged Comms attachments, so retrying a failed or
/// ambiguous send reuses earlier uploads instead of uploading the same file again.
#[derive(Debug, Default, Clone)]
pub struct UploadedAttachmentIds {
    by_pending_id: HashMap<String, String>,
}

impl UploadedAttachmentIds {
    pub fn get(&self, pending_id: &str) -> Option<&str> {
        self.by_pending_id.get(pending_id).map(String::as_str)
    }

    pub fn record(&mut self, pending_id: impl Into<String>, uploaded_id: impl Into<String>) {
        self.by_pending_id.insert(pending_id.into(), uploaded_id.into());
    }

    pub fn forget(&mut self, pending_id: &str) {
        self.by_pending_id.remove(pending_id);
    }

    /// Drops cached ids for attachments that are no longer staged.
    pub fn retain_pending<'a>(&mut self, pending_ids: impl IntoIterator<Item = &'a str>) {
        let keep: HashSet<&str> = pending_ids.into_iter().collect();
        self.by_pending_id.retain(|k, _| keep.contains(k.as_str()));
    }

    pub fn clear(&mut self) {
        self.by_pending_id.clear();
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.by_pending_id.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_seq_only_latest_token_is_current() {
        let mut seq = RequestSeq::default();
        let a = seq.next();
        let b = seq.next();
        assert!(!seq.is_current(a));
        assert!(seq.is_current(b));
        assert_eq!(seq.current(), b);
    }

    #[test]
    fn bot_form_rejects_other_bot_or_surface() {
        let owner = BotSettingsFormOwner::new(BotEditorSurface::Inline, "bot-a");
        assert!(bot_form_matches(
            Some(&owner),
            Some(BotEditorSurface::Inline),
            Some("bot-a")
        ));
        // Same surface, different bot: must not save A's form into B.
        assert!(!bot_form_matches(
            Some(&owner),
            Some(BotEditorSurface::Inline),
            Some("bot-b")
        ));
        // Same bot id but the form was loaded by the other surface.
        assert!(!bot_form_matches(
            Some(&owner),
            Some(BotEditorSurface::AppSettings),
            Some("bot-a")
        ));
        assert!(!bot_form_matches(None, Some(BotEditorSurface::Inline), Some("bot-a")));
        assert!(!bot_form_matches(Some(&owner), None, Some("bot-a")));
        assert!(!bot_form_matches(Some(&owner), Some(BotEditorSurface::Inline), None));
    }

    #[test]
    fn in_flight_sends_block_duplicates_until_finished() {
        let mut g = InFlightSends::default();
        let t1 = g.try_begin("s1").expect("first send starts");
        assert!(g.try_begin("s1").is_none(), "second Enter while sending is ignored");
        assert!(g.try_begin("s2").is_some(), "other sessions are independent");
        g.finish("s1", t1);
        assert!(!g.is_in_flight("s1"));
        assert!(g.try_begin("s1").is_some());
        g.clear();
        assert!(!g.is_in_flight("s1") && !g.is_in_flight("s2"));
    }

    #[test]
    fn in_flight_sends_cleared_by_reconnect_and_interrupt() {
        let mut g = InFlightSends::default();
        // Reconnect (same server included) clears every hung send.
        let hung = g.try_begin("s1").unwrap();
        g.try_begin("s2").unwrap();
        g.clear();
        assert!(!g.is_in_flight("s1") && !g.is_in_flight("s2"));

        // Interrupt clears only that session.
        g.try_begin("s1").unwrap();
        g.try_begin("s2").unwrap();
        g.clear_session("s1");
        assert!(!g.is_in_flight("s1"));
        assert!(g.is_in_flight("s2"));

        // A new send starts; the old hung request finishing late must not release it.
        let fresh = g.try_begin("s1").unwrap();
        g.finish("s1", hung);
        assert!(g.is_in_flight("s1"), "stale completion keeps the newer guard");
        g.finish("s1", fresh);
        assert!(!g.is_in_flight("s1"));
    }

    #[test]
    fn hung_send_times_out_and_releases_guard() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let mut g = InFlightSends::default();
        let ticket = g.try_begin("s1").unwrap();
        let res: Result<(), String> = rt.block_on(with_send_timeout(
            std::time::Duration::from_millis(20),
            std::future::pending::<Result<(), std::io::Error>>(),
        ));
        let err = res.expect_err("hung request must fail");
        assert!(err.contains("timed out"), "{err}");
        // The send callback's failure path releases the guard.
        g.finish("s1", ticket);
        assert!(!g.is_in_flight("s1"));

        let ok: Result<u8, String> = rt.block_on(with_send_timeout(
            std::time::Duration::from_secs(1),
            async { Ok::<u8, std::io::Error>(7) },
        ));
        assert_eq!(ok, Ok(7));
    }

    #[test]
    fn picked_attachments_route_to_origin_session() {
        use AttachmentDestination::*;
        assert_eq!(route_picked_attachments(Some("a"), Some("a"), true), ActiveComposer);
        assert_eq!(
            route_picked_attachments(Some("a"), Some("b"), true),
            SessionDraft("a".into())
        );
        assert_eq!(
            route_picked_attachments(Some("a"), None, true),
            SessionDraft("a".into())
        );
        assert_eq!(route_picked_attachments(None, None, true), ActiveComposer);
        assert_eq!(route_picked_attachments(None, Some("b"), true), Discard);
        assert_eq!(route_picked_attachments(Some("a"), Some("a"), false), Discard);
    }

    #[test]
    fn remove_sent_keeps_newly_staged_items() {
        let mut pending = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let sent: HashSet<String> = ["a".to_string(), "b".to_string()].into_iter().collect();
        remove_sent_by_id(&mut pending, &sent, |s| s.as_str());
        assert_eq!(pending, vec!["c".to_string()]);
        remove_sent_by_id(&mut pending, &HashSet::new(), |s| s.as_str());
        assert_eq!(pending, vec!["c".to_string()]);
    }

    #[test]
    fn restore_prompt_does_not_clobber_newer_prompt() {
        let mut slot: Option<&str> = None;
        assert!(restore_prompt_if_vacant(&mut slot, "old"));
        assert_eq!(slot, Some("old"));
        let mut slot = Some("newer");
        assert!(!restore_prompt_if_vacant(&mut slot, "old"));
        assert_eq!(slot, Some("newer"));
    }

    #[test]
    fn uploaded_ids_are_reused_and_pruned() {
        let mut ids = UploadedAttachmentIds::default();
        ids.record("p1", "u1");
        ids.record("p2", "u2");
        assert_eq!(ids.get("p1"), Some("u1"));
        ids.retain_pending(["p2"]);
        assert_eq!(ids.get("p1"), None);
        assert_eq!(ids.get("p2"), Some("u2"));
        ids.forget("p2");
        assert_eq!(ids.len(), 0);
        ids.record("p3", "u3");
        ids.clear();
        assert_eq!(ids.get("p3"), None);
    }
}
