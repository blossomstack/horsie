use std::collections::{HashMap, HashSet};
use chrono::{DateTime, Utc};
use horsie_api::user_inbox::{
    UserInboxAnswer, UserInboxAnswerInput, UserInboxItem, UserInboxItemType, UserInboxKind,
    UserInboxQuestion, UserInboxQuestionOption, UserInboxStatus, UserInboxUrgency,
};

// ---------------------------------------------------------------------------------------------
// Inbox v2 question model (#HorsieDev/236). Shared by the For Me cards and the inline chat
// approval, mirroring `web/src/features/inbox/questionModel.ts`.
// ---------------------------------------------------------------------------------------------

/// How an item (or an inline chat prompt) is rendered and answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    /// Informational: one "Got it" (acknowledge).
    Fyi,
    /// Creator questions, answered through `/answer`.
    Question,
    /// Pre-v2 item: Done / Not now.
    Legacy,
    /// Tool approval (system question `decision`).
    Approval,
    /// `ask_user` (system question `answer`).
    AskUser,
    /// A server without `itemType`: Done / Dismiss through `/resolve`.
    PreV2,
}

pub fn prompt_kind(item: &UserInboxItem) -> PromptKind {
    match item.item_type {
        None => PromptKind::PreV2,
        Some(UserInboxItemType::Fyi) => PromptKind::Fyi,
        Some(UserInboxItemType::Question) => {
            let key = item.dedup_key.as_deref().unwrap_or("");
            if item.legacy == Some(true) {
                PromptKind::Legacy
            } else if item.pending_approval.is_some() || key.starts_with("approval:") {
                PromptKind::Approval
            } else if item.pending_question.is_some() || key.starts_with("question:") {
                PromptKind::AskUser
            } else {
                PromptKind::Question
            }
        }
    }
}

impl PromptKind {
    pub fn is_system(self) -> bool {
        matches!(self, Self::Approval | Self::AskUser)
    }

    pub fn note_policy(self) -> NotePolicy {
        match self {
            Self::Approval => NotePolicy::DenyReason,
            Self::AskUser => NotePolicy::None,
            _ => NotePolicy::Optional,
        }
    }

    /// Badge text on the card.
    pub fn badge(self, item: &UserInboxItem) -> String {
        match self {
            Self::Fyi => "FYI".to_string(),
            Self::Approval => "Approval".to_string(),
            Self::AskUser => "Question".to_string(),
            Self::Question => match item.questions.as_ref().map(Vec::len).unwrap_or(0) {
                n if n > 1 => format!("{n} questions"),
                _ => "Question".to_string(),
            },
            Self::Legacy | Self::PreV2 => kind_label(&item.kind).to_string(),
        }
    }
}

/// One-step prompts, where choosing an option sends it right away (as on main):
/// - `Legacy`: Done / Not now;
/// - `Approval`: Allow once / Allow for session (Deny first asks for an optional reason);
/// - `Single`: `ask_user` with one single-select question, options and no "Other".
///
/// Everything else picks options, then Submit. Mirrors web `instantMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstantMode {
    Legacy,
    Approval,
    Single,
}

pub fn instant_mode(kind: PromptKind, questions: &[UserInboxQuestion]) -> Option<InstantMode> {
    match kind {
        PromptKind::Legacy => Some(InstantMode::Legacy),
        PromptKind::Approval => Some(InstantMode::Approval),
        PromptKind::AskUser
            if questions.len() == 1
                && !questions[0].multi
                && !questions[0].allow_other
                && !questions[0].options.is_empty() =>
        {
            Some(InstantMode::Single)
        }
        _ => None,
    }
}

/// What a key press does on a focused form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    None,
    /// Toggle option `n` (1-based) of the active question.
    Pick(usize),
    /// One-step prompt: send this option now.
    Choose(String),
    /// Approval: show the deny reason field.
    OpenDeny,
    ConfirmDeny,
    Submit,
    Acknowledge,
}

/// Key handling for a form, shared by the For Me cards and the chat approval card. Keys
/// typed into a text field (note, Other…, deny reason, or the chat composer, which never
/// has the form's focus) never choose options.
pub fn key_action(
    kind: PromptKind,
    questions: &[UserInboxQuestion],
    form: &QuestionForm,
    key: &str,
    text_input_focused: bool,
    locked: bool,
) -> KeyAction {
    if locked || text_input_focused {
        // Enter in the note / deny reason / Other… inputs is handled by their own
        // subscriptions; digits there are text.
        return KeyAction::None;
    }
    let instant = instant_mode(kind, questions);
    if key == "enter" {
        return match (kind, instant) {
            (PromptKind::Fyi, _) => KeyAction::Acknowledge,
            (_, Some(InstantMode::Approval)) if form.deny_open => KeyAction::ConfirmDeny,
            // One-step prompts have no Submit: Enter alone must not send a choice.
            (_, Some(_)) | (PromptKind::PreV2, _) => KeyAction::None,
            _ => KeyAction::Submit,
        };
    }
    let Some(n) = key
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=MAX_KEYBOARD_OPTIONS).contains(n))
    else {
        return KeyAction::None;
    };
    match instant {
        // With the deny box open only Confirm deny / Cancel act: digits must not send Allow.
        Some(InstantMode::Approval) if form.deny_open => KeyAction::None,
        Some(mode) => match questions.first().and_then(|q| q.options.get(n - 1)) {
            Some(opt) if mode == InstantMode::Approval && opt.id == APPROVAL_OPTION_DENY => {
                KeyAction::OpenDeny
            }
            Some(opt) => KeyAction::Choose(opt.id.clone()),
            None => KeyAction::None,
        },
        None if matches!(kind, PromptKind::Fyi | PromptKind::PreV2) => KeyAction::None,
        None => KeyAction::Pick(n),
    }
}

/// Approvals take a note only with Deny (the deny reason); `ask_user` takes none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotePolicy {
    Optional,
    DenyReason,
    None,
}

/// Which form a click or key belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FormTarget {
    /// An inbox item, by id.
    Inbox(String),
    /// The inline approval of a chat session: (session id, approval request id). Keyed by the
    /// request too, so a later approval in the same session starts fresh.
    ChatApproval(String, String),
}

pub const MAX_KEYBOARD_OPTIONS: usize = 6;

/// Chat notice when the server reports an approval decision as not delivered (the prompt
/// was already answered elsewhere); same wording as the web 409.
pub fn approval_not_delivered_notice() -> String {
    format!("Approval: {CONFLICT_MESSAGE}")
}
pub const CONFLICT_MESSAGE: &str = "Already answered elsewhere.";
pub const OFFLINE_MESSAGE: &str = "Not connected to the server. Your answers are kept; try again when you reconnect.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError {
    /// 409: the prompt is no longer pending.
    Conflict,
    /// The server could not be reached.
    Offline,
    /// Anything else (a 400 message is user-presentable).
    Other(String),
}

impl SubmitError {
    pub fn from_client(err: &horsie_client::ClientError) -> Self {
        if err.is_conflict() {
            Self::Conflict
        } else if err.is_transport() {
            Self::Offline
        } else {
            Self::Other(
                err.api_message()
                    .map(str::to_string)
                    .unwrap_or_else(|| err.to_string()),
            )
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Conflict => CONFLICT_MESSAGE,
            Self::Offline => OFFLINE_MESSAGE,
            Self::Other(msg) => msg,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuestionDraft {
    pub option_ids: Vec<String>,
    pub other_text: String,
    /// "Other…" expanded (always, when the question has no options).
    pub other_open: bool,
    /// The user changed this draft (picked, typed, toggled "Other…" or chose Change). An
    /// untouched draft only holds the creator's defaults, so it must never replace an answer
    /// saved elsewhere.
    pub touched: bool,
}

impl QuestionDraft {
    pub fn fresh(q: &UserInboxQuestion) -> Self {
        let defaults: Vec<String> = q
            .default_option_ids
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|id| q.options.iter().any(|o| &o.id == id))
            .collect();
        Self {
            option_ids: if q.multi {
                defaults
            } else {
                defaults.into_iter().take(1).collect()
            },
            other_text: String::new(),
            other_open: q.allow_other && q.options.is_empty(),
            touched: false,
        }
    }

    /// Re-opens a saved answer for editing (Change: a deliberate re-answer).
    pub fn from_answer(q: &UserInboxQuestion, answer: &UserInboxAnswer) -> Self {
        let other = answer.other_text.clone().unwrap_or_default();
        Self {
            option_ids: answer
                .option_ids
                .iter()
                .filter(|id| q.options.iter().any(|o| &o.id == *id))
                .cloned()
                .collect(),
            other_open: (q.allow_other && q.options.is_empty()) || !other.trim().is_empty(),
            other_text: other,
            touched: true,
        }
    }

    pub fn is_answered(&self) -> bool {
        !self.option_ids.is_empty() || !self.other_text.trim().is_empty()
    }

    /// Typing in "Other…". Re-syncing the same text (e.g. flushing the shared input) isn't an edit.
    pub fn set_other_text(&mut self, text: String) {
        if self.other_text != text {
            self.other_text = text;
            self.touched = true;
        }
    }

    /// Single-select: radio that can be cleared; multi-select: checkbox.
    pub fn toggle(&mut self, q: &UserInboxQuestion, option_id: &str) {
        self.touched = true;
        let has = self.option_ids.iter().any(|id| id == option_id);
        if q.multi {
            if has {
                self.option_ids.retain(|id| id != option_id);
            } else {
                self.option_ids.push(option_id.to_string());
            }
        } else if has {
            self.option_ids.clear();
        } else {
            self.option_ids = vec![option_id.to_string()];
        }
    }
}

pub fn saved_answer<'a>(answers: &'a [UserInboxAnswer], question_id: &str) -> Option<&'a UserInboxAnswer> {
    answers.iter().find(|a| a.question_id == question_id)
}

/// In-progress answers for one item. Questions with a saved answer have no draft (they
/// render collapsed) unless the user chose "Change".
#[derive(Debug, Clone, Default)]
pub struct QuestionForm {
    pub drafts: HashMap<String, QuestionDraft>,
    pub note: String,
    pub note_open: bool,
    /// The question last clicked; digits pick its options.
    pub focused_question: Option<String>,
    /// The questions this form was built for; a re-posted item with other questions gets a
    /// fresh form (see [`QuestionForm::matches`]).
    pub signature: String,
    /// Approvals: Deny was chosen and the optional reason field is showing.
    pub deny_open: bool,
}

impl QuestionForm {
    pub fn new(questions: &[UserInboxQuestion], answers: &[UserInboxAnswer]) -> Self {
        let drafts = questions
            .iter()
            .filter(|q| saved_answer(answers, &q.id).is_none())
            .map(|q| (q.id.clone(), QuestionDraft::fresh(q)))
            .collect();
        Self {
            drafts,
            signature: Self::signature(questions),
            ..Self::default()
        }
    }

    /// Everything the server compares when deciding whether a re-post keeps saved answers
    /// (ids, prompts, labels, descriptions, defaults, flags): the serialized questions.
    pub fn signature(questions: &[UserInboxQuestion]) -> String {
        serde_json::to_string(questions).unwrap_or_default()
    }

    pub fn matches(&self, questions: &[UserInboxQuestion]) -> bool {
        self.signature == Self::signature(questions)
    }

    /// Brings the drafts in line with the latest `answers` (a live update may bring answers
    /// saved on another device):
    /// - an untouched draft (defaults only) of a question that now has a saved answer is
    ///   dropped, so the question collapses to that answer instead of overwriting it;
    /// - a question with neither a draft nor a saved answer (e.g. one that appeared after the
    ///   form was built) gets a fresh draft, so the form can always be completed.
    ///
    /// Drafts the user touched are kept (they re-answer on purpose).
    pub fn reconcile_drafts(&mut self, questions: &[UserInboxQuestion], answers: &[UserInboxAnswer]) {
        self.drafts
            .retain(|id, d| d.touched || saved_answer(answers, id).is_none());
        for q in questions {
            if !self.drafts.contains_key(&q.id) && saved_answer(answers, &q.id).is_none() {
                self.drafts.insert(q.id.clone(), QuestionDraft::fresh(q));
            }
        }
    }

    /// Opens or closes "Other…". Closing discards the typed text so it isn't sent.
    pub fn toggle_other(&mut self, question_id: &str) -> Option<bool> {
        self.focused_question = Some(question_id.to_string());
        let draft = self.drafts.get_mut(question_id)?;
        draft.touched = true;
        draft.other_open = !draft.other_open;
        if !draft.other_open {
            draft.other_text.clear();
        }
        Some(draft.other_open)
    }

    pub fn toggle(&mut self, q: &UserInboxQuestion, option_id: &str) {
        self.focused_question = Some(q.id.clone());
        self.drafts
            .entry(q.id.clone())
            .or_insert_with(|| QuestionDraft::fresh(q))
            .toggle(q, option_id);
    }

    pub fn edit_saved(&mut self, q: &UserInboxQuestion, answer: &UserInboxAnswer) {
        self.focused_question = Some(q.id.clone());
        self.drafts
            .insert(q.id.clone(), QuestionDraft::from_answer(q, answer));
    }

    pub fn keep_saved(&mut self, question_id: &str) {
        self.drafts.remove(question_id);
    }

    /// Every question is either saved (and not being edited) or has an answered draft.
    pub fn is_complete(&self, questions: &[UserInboxQuestion], answers: &[UserInboxAnswer]) -> bool {
        !questions.is_empty()
            && questions.iter().all(|q| match self.drafts.get(&q.id) {
                Some(d) => d.is_answered(),
                None => saved_answer(answers, &q.id).is_some(),
            })
    }

    /// "Save progress": multi-question items with some, but not all, answers.
    pub fn can_save_partial(&self, questions: &[UserInboxQuestion], answers: &[UserInboxAnswer]) -> bool {
        questions.len() > 1
            && !self.is_complete(questions, answers)
            && questions
                .iter()
                .any(|q| self.drafts.get(&q.id).is_some_and(QuestionDraft::is_answered))
    }

    /// Answer inputs for every answered draft, in question order. An untouched draft (defaults
    /// only) is skipped when the question already has a saved answer, so it never overwrites an
    /// answer given elsewhere; untouched defaults of unanswered questions are sent (accepted).
    pub fn answer_inputs(
        &self,
        questions: &[UserInboxQuestion],
        answers: &[UserInboxAnswer],
    ) -> Vec<UserInboxAnswerInput> {
        questions
            .iter()
            .filter_map(|q| {
                let d = self.drafts.get(&q.id).filter(|d| d.is_answered())?;
                if !d.touched && saved_answer(answers, &q.id).is_some() {
                    return None;
                }
                let other = d.other_text.trim();
                Some(UserInboxAnswerInput::new(
                    q.id.clone(),
                    d.option_ids.clone(),
                    (q.allow_other && !other.is_empty()).then(|| other.to_string()),
                ))
            })
            .collect()
    }

    /// After a partial save, the saved questions collapse.
    pub fn drop_saved(&mut self, inputs: &[UserInboxAnswerInput]) {
        for a in inputs {
            self.drafts.remove(&a.question_id);
        }
    }

    /// The focused question if it is open, else the first open unanswered one, else the
    /// first open one.
    pub fn active_question<'a>(&self, questions: &'a [UserInboxQuestion]) -> Option<&'a UserInboxQuestion> {
        if let Some(id) = self.focused_question.as_deref() {
            if self.drafts.contains_key(id) {
                return questions.iter().find(|q| q.id == id);
            }
        }
        let open: Vec<&UserInboxQuestion> =
            questions.iter().filter(|q| self.drafts.contains_key(&q.id)).collect();
        open.iter()
            .find(|q| !self.drafts[&q.id].is_answered())
            .or(open.first())
            .copied()
    }

    /// Digit `n` (1-based) picks option `n` of the active question. Returns whether it applied.
    pub fn pick_by_number(&mut self, questions: &[UserInboxQuestion], n: usize) -> bool {
        let Some(q) = self.active_question(questions) else {
            return false;
        };
        if n == 0 || n > q.options.len().min(MAX_KEYBOARD_OPTIONS) {
            return false;
        }
        let option_id = q.options[n - 1].id.clone();
        let focused = self.focused_question.clone();
        self.toggle(q, &option_id);
        // Keep focus where it was: digits shouldn't move it.
        self.focused_question = focused.or(Some(q.id.clone()));
        true
    }

    pub fn is_deny_selected(&self) -> bool {
        self.drafts
            .get(APPROVAL_QUESTION_ID)
            .is_some_and(|d| d.option_ids.iter().any(|id| id == APPROVAL_OPTION_DENY))
    }

    /// The note to send, per the kind's policy (approvals: only with Deny).
    pub fn note_for_submit(&self, policy: NotePolicy) -> Option<String> {
        let show = match policy {
            NotePolicy::Optional => self.note_open,
            NotePolicy::DenyReason => self.is_deny_selected(),
            NotePolicy::None => false,
        };
        let note = self.note.trim();
        (show && !note.is_empty()).then(|| note.to_string())
    }

    pub fn answered_draft_count(&self, questions: &[UserInboxQuestion]) -> (usize, usize) {
        let open: Vec<_> = questions.iter().filter(|q| self.drafts.contains_key(&q.id)).collect();
        let answered = open.iter().filter(|q| self.drafts[&q.id].is_answered()).count();
        (answered, open.len())
    }
}

pub fn answer_summary(answer: &UserInboxAnswer) -> String {
    let mut parts = answer.option_labels.clone();
    if let Some(other) = answer.other_text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if parts.is_empty() {
            parts.push(other.to_string());
        } else {
            parts.push(format!("Other: {other}"));
        }
    }
    if parts.is_empty() {
        "Answered".to_string()
    } else {
        parts.join(", ")
    }
}

pub fn selection_hint(q: &UserInboxQuestion) -> &'static str {
    if q.options.is_empty() {
        "Type an answer"
    } else if q.multi {
        "Choose any"
    } else {
        "Choose one"
    }
}

pub use horsie_extensions::{
    APPROVAL_OPTION_ALLOW_ONCE, APPROVAL_OPTION_ALLOW_SESSION, APPROVAL_OPTION_DENY,
    APPROVAL_QUESTION_ID,
};

/// The approval question as the server stores it (same ids as
/// `horsie_extensions::approval_user_inbox_question`), for the inline chat approval.
pub fn approval_question() -> UserInboxQuestion {
    let opt = |id: &str, label: &str| UserInboxQuestionOption::new(id.to_string(), label.to_string(), None);
    UserInboxQuestion::new(
        APPROVAL_QUESTION_ID.to_string(),
        "Allow this tool call?".to_string(),
        vec![
            opt(APPROVAL_OPTION_ALLOW_ONCE, "Allow once"),
            opt(APPROVAL_OPTION_ALLOW_SESSION, "Allow for session"),
            opt(APPROVAL_OPTION_DENY, "Deny"),
        ],
        false,
        false,
        None,
    )
}

/// Maps an approval answer to the session decision (`deny` carries the reason).
pub fn approval_decision_from_answers(
    answers: &[UserInboxAnswerInput],
    note: Option<String>,
) -> Option<horsie_core::ApprovalDecision> {
    let choice = answers
        .iter()
        .find(|a| a.question_id == APPROVAL_QUESTION_ID)?
        .option_ids
        .first()?;
    match choice.as_str() {
        APPROVAL_OPTION_ALLOW_ONCE => Some(horsie_core::ApprovalDecision::AllowOnce),
        APPROVAL_OPTION_ALLOW_SESSION => Some(horsie_core::ApprovalDecision::AllowForSession),
        APPROVAL_OPTION_DENY => Some(horsie_core::ApprovalDecision::Deny(
            note.unwrap_or_else(|| "User denied tool execution".to_string()),
        )),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserInboxStatusFilter {
    #[default]
    Open,
    Resolved,
}

impl UserInboxStatusFilter {
    #[cfg(test)]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Resolved => "Resolved",
        }
    }

    pub fn matches(&self, status: &UserInboxStatus) -> bool {
        match self {
            Self::Open => matches!(status, UserInboxStatus::Open),
            Self::Resolved => matches!(status, UserInboxStatus::Done | UserInboxStatus::Dismissed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrgencyTone {
    Violet,
    Amber,
    Subtle,
    Muted,
}

#[derive(Debug, Clone, Default)]
pub struct UserInboxState {
    pub items: Vec<UserInboxItem>,
    pub open_count: u64,
    pub status_filter: UserInboxStatusFilter,
    pub space_filter: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    /// Item ID currently being mutated (resolve/reopen/acknowledge).
    pub busy_item_id: Option<String>,
    /// Approval item IDs whose command/arguments preview is expanded.
    pub expanded_approval_ids: HashSet<String>,
    /// In-progress answers per open question item (and the inline chat approval).
    pub forms: HashMap<FormTarget, QuestionForm>,
    /// Inline error per item (validation, offline, 409).
    pub item_errors: HashMap<String, String>,
    /// View-level notice, e.g. "already answered elsewhere" after a 409.
    pub notice: Option<String>,
    /// The (form, question) whose "Other…" text is bound to the shared question input.
    pub active_other: Option<(FormTarget, String)>,
    /// The (form, question) whose text is currently loaded into that input.
    pub synced_other: Option<(FormTarget, String)>,
    /// The form whose note (or deny reason) is bound to the shared note input.
    pub active_note: Option<FormTarget>,
    /// The item that digits / Enter act on: the last card the user clicked.
    pub focused_item_id: Option<String>,
    /// Item IDs with an in-flight answer submission.
    pub submitting_item_ids: HashSet<String>,
}

impl UserInboxState {
    pub fn replace_items(&mut self, items: Vec<UserInboxItem>, open_count: u64) {
        let open_ids: HashSet<String> = items
            .iter()
            .filter(|item| matches!(item.status, UserInboxStatus::Open))
            .map(|item| item.id.clone())
            .collect();
        // Drop per-item state (answers in progress, errors, expanded previews) for items that
        // are no longer open.
        let mut stale: HashSet<String> = HashSet::new();
        for target in self.forms.keys() {
            if let FormTarget::Inbox(id) = target {
                stale.insert(id.clone());
            }
        }
        stale.extend(self.item_errors.keys().cloned());
        stale.extend(self.expanded_approval_ids.iter().cloned());
        stale.extend(self.submitting_item_ids.iter().cloned());
        stale.retain(|id| !open_ids.contains(id));
        for id in stale {
            self.clear_item_ephemeral_state(&id);
        }
        self.items = items;
        self.open_count = open_count;
        self.loading = false;
        self.error = None;
    }

    pub fn set_open_count(&mut self, open_count: u64) {
        self.open_count = open_count;
    }

    pub fn upsert_item(&mut self, updated: UserInboxItem) {
        let still_live = matches!(updated.status, UserInboxStatus::Open);
        let updated_id = updated.id.clone();
        if let Some(slot) = self.items.iter_mut().find(|item| item.id == updated.id) {
            *slot = updated;
        } else {
            self.items.push(updated);
        }
        if !still_live {
            self.clear_item_ephemeral_state(&updated_id);
        }
        self.open_count = self
            .items
            .iter()
            .filter(|item| matches!(item.status, UserInboxStatus::Open))
            .count() as u64;
        self.busy_item_id = None;
        self.error = None;
    }

    pub fn clear_item_ephemeral_state(&mut self, item_id: &str) {
        let target = FormTarget::Inbox(item_id.to_string());
        self.expanded_approval_ids.remove(item_id);
        self.submitting_item_ids.remove(item_id);
        self.item_errors.remove(item_id);
        self.forms.remove(&target);
        if self.active_note.as_ref() == Some(&target) {
            self.active_note = None;
        }
        if self.active_other.as_ref().is_some_and(|(t, _)| *t == target) {
            self.active_other = None;
        }
        if self.synced_other.as_ref().is_some_and(|(t, _)| *t == target) {
            self.synced_other = None;
        }
        if self.focused_item_id.as_deref() == Some(item_id) {
            self.focused_item_id = None;
        }
    }

    pub fn toggle_approval_expanded(&mut self, item_id: &str) {
        if !self.expanded_approval_ids.remove(item_id) {
            self.expanded_approval_ids.insert(item_id.to_string());
        }
    }

    pub fn has_open_expiring_items(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(item.status, UserInboxStatus::Open)
                && item.pending_approval.is_some()
                && item.expires_at.as_deref().is_some_and(|s| !s.trim().is_empty())
        })
    }

    pub fn item(&self, item_id: &str) -> Option<&UserInboxItem> {
        self.items.iter().find(|i| i.id == item_id)
    }

    /// The form for an open question item, created from its questions and saved answers.
    /// (The app goes through `TiApp::form_entry`, which also covers chat approvals.)
    #[cfg(test)]
    pub fn form_mut(&mut self, item_id: &str) -> Option<&mut QuestionForm> {
        let item = self.items.iter().find(|i| i.id == item_id)?;
        if !matches!(item.status, UserInboxStatus::Open) {
            return None;
        }
        let questions = item.questions.clone().unwrap_or_default();
        let answers = item.answers.clone().unwrap_or_default();
        let form = self
            .forms
            .entry(FormTarget::Inbox(item_id.to_string()))
            .or_insert_with(|| QuestionForm::new(&questions, &answers));
        if !form.matches(&questions) {
            *form = QuestionForm::new(&questions, &answers);
        }
        form.reconcile_drafts(&questions, &answers);
        Some(form)
    }

    /// The item digits and Enter act on: the card the user last clicked, while it is still
    /// open. No fallback, so a key never acts on an item the user didn't pick (same as web,
    /// where keys only reach the focused card).
    pub fn keyboard_item_id(&self) -> Option<String> {
        let id = self.focused_item_id.as_deref()?;
        self.item(id)
            .filter(|item| {
                matches!(item.status, UserInboxStatus::Open)
                    && !matches!(prompt_kind(item), PromptKind::PreV2)
            })
            .map(|_| id.to_string())
    }

    /// Whether a form is locked (submission in flight or a timed-out approval); keys are
    /// ignored then, like the disabled controls.
    pub fn is_item_locked(&self, item_id: &str, now: DateTime<Utc>) -> bool {
        self.submitting_item_ids.contains(item_id)
            || self.item(item_id).is_some_and(|item| {
                item.pending_approval.is_some()
                    && item
                        .expires_at
                        .as_deref()
                        .and_then(|ts| format_remaining_countdown(ts, now))
                        .as_deref()
                        == Some("Timed out")
            })
    }

    /// Marks an item as having an answer in flight. `false` if one already is, so a double
    /// click or a repeated key sends once.
    pub fn begin_submit(&mut self, item_id: &str) -> bool {
        self.submitting_item_ids.insert(item_id.to_string())
    }

    /// A chat approval decision the server reported as not delivered (answered elsewhere):
    /// drops that session's approval forms and the note binding, and returns the notice.
    /// The caller clears the note input and refreshes the inbox (its item changed too).
    pub fn on_approval_not_delivered(&mut self, session_id: &str) -> String {
        let is_session = |t: &FormTarget| matches!(t, FormTarget::ChatApproval(sid, _) if sid == session_id);
        self.forms.retain(|t, _| !is_session(t));
        if self.active_note.as_ref().is_some_and(is_session) {
            self.active_note = None;
        }
        approval_not_delivered_notice()
    }

    /// Records a failed submission: a 409 also sets the view notice.
    pub fn record_item_error(&mut self, item_id: &str, title: &str, error: SubmitError) {
        if error == SubmitError::Conflict {
            self.notice = Some(format!("“{title}”: {CONFLICT_MESSAGE} The inbox was refreshed."));
        }
        self.item_errors
            .insert(item_id.to_string(), error.message().to_string());
    }

    pub fn clear_space_filter_if_missing(&mut self, valid_space_ids: &[String]) -> bool {
        if let Some(ref fid) = self.space_filter {
            if !valid_space_ids.iter().any(|id| id == fid) {
                self.space_filter = None;
                return true;
            }
        }
        false
    }

    pub fn visible_items(&self) -> Vec<&UserInboxItem> {
        let mut out: Vec<&UserInboxItem> = self
            .items
            .iter()
            .filter(|item| self.status_filter.matches(&item.status))
            .filter(|item| match self.space_filter.as_deref() {
                None => true,
                Some(space_id) => item.space_id == space_id,
            })
            .collect();
        match self.status_filter {
            UserInboxStatusFilter::Open => {
                out.sort_by(|a, b| {
                    urgency_rank(&b.urgency)
                        .cmp(&urgency_rank(&a.urgency))
                        .then_with(|| b.created_at.cmp(&a.created_at))
                });
            }
            UserInboxStatusFilter::Resolved => {
                out.sort_by(|a, b| {
                    let a_ts = a.resolved_at.as_deref().unwrap_or(&a.updated_at);
                    let b_ts = b.resolved_at.as_deref().unwrap_or(&b.updated_at);
                    b_ts.cmp(a_ts)
                });
            }
        }
        out
    }

    pub fn has_open_urgent(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(item.status, UserInboxStatus::Open)
                && matches!(item.urgency, UserInboxUrgency::Urgent)
        })
    }

    pub fn count_for_filter(&self, filter: UserInboxStatusFilter) -> usize {
        self.items
            .iter()
            .filter(|item| filter.matches(&item.status))
            .filter(|item| match self.space_filter.as_deref() {
                None => true,
                Some(space_id) => item.space_id == space_id,
            })
            .count()
    }
}

pub fn urgency_rank(urgency: &UserInboxUrgency) -> u8 {
    match urgency {
        UserInboxUrgency::Urgent => 3,
        UserInboxUrgency::High => 2,
        UserInboxUrgency::Normal => 1,
        UserInboxUrgency::Low => 0,
    }
}

pub fn urgency_label(urgency: &UserInboxUrgency) -> &'static str {
    match urgency {
        UserInboxUrgency::Urgent => "Urgent",
        UserInboxUrgency::High => "High",
        UserInboxUrgency::Normal => "Normal",
        UserInboxUrgency::Low => "Low",
    }
}

pub fn should_show_urgency_pill(urgency: &UserInboxUrgency) -> bool {
    matches!(urgency, UserInboxUrgency::Urgent | UserInboxUrgency::High)
}

pub fn urgency_tone(urgency: &UserInboxUrgency) -> UrgencyTone {
    match urgency {
        UserInboxUrgency::Urgent => UrgencyTone::Violet,
        UserInboxUrgency::High => UrgencyTone::Amber,
        UserInboxUrgency::Normal => UrgencyTone::Subtle,
        UserInboxUrgency::Low => UrgencyTone::Muted,
    }
}

pub fn kind_label(kind: &UserInboxKind) -> &'static str {
    match kind {
        UserInboxKind::Decision => "Decision",
        UserInboxKind::Approval => "Approval",
        UserInboxKind::Credentials => "Credentials",
        UserInboxKind::Review => "Review",
        UserInboxKind::Action => "Action",
    }
}

pub fn status_label(status: &UserInboxStatus) -> &'static str {
    match status {
        UserInboxStatus::Open => "Open",
        UserInboxStatus::Done => "Done",
        UserInboxStatus::Dismissed => "Dismissed",
    }
}

/// Length of the `horsie://settings/secrets` prefix (legacy `ti://` and any letter case accepted)
/// when `link` is a Settings → Secrets deep link; `None` otherwise.
pub fn secrets_settings_link_prefix_len(link: &str) -> Option<usize> {
    let bytes = link.as_bytes();
    ["horsie://settings/secrets", "ti://settings/secrets"]
        .into_iter()
        .find(|prefix| {
            let len = prefix.len();
            bytes
                .get(..len)
                .is_some_and(|b| b.eq_ignore_ascii_case(prefix.as_bytes()))
                && matches!(bytes.get(len), None | Some(b'/' | b'?' | b'#'))
        })
        .map(str::len)
}

/// True for a Settings → Secrets deep link. Shared by the button label and the link router.
pub fn is_secrets_settings_link(link: &str) -> bool {
    secrets_settings_link_prefix_len(link.trim()).is_some()
}

pub fn link_button_label(link: &str) -> &'static str {
    let trimmed = link.trim();
    if trimmed.starts_with("horsie://page/") || trimmed.starts_with("ti://page/") {
        "Open Page"
    } else if trimmed.starts_with("horsie://issue/") || trimmed.starts_with("ti://issue/") {
        "Open Issue"
    } else if trimmed.starts_with("horsie://session/") || trimmed.starts_with("ti://session/") {
        "Open Chat"
    } else if trimmed.starts_with("horsie://space/") || trimmed.starts_with("ti://space/") {
        "Open Space"
    } else if is_secrets_settings_link(trimmed) {
        "Open Secrets"
    } else {
        "Open Link"
    }
}

/// Formats an RFC 3339 expiration timestamp as a compact live countdown label
/// (e.g. `"8m 42s left"`, `"42s left"`, or `"Timed out"` when elapsed).
pub fn format_remaining_countdown(expires_at: &str, now: DateTime<Utc>) -> Option<String> {
    let expires = DateTime::parse_from_rfc3339(expires_at.trim()).ok()?;
    let remaining_secs = (expires.with_timezone(&Utc) - now).num_seconds();
    if remaining_secs <= 0 {
        return Some("Timed out".to_string());
    }
    if remaining_secs < 60 {
        return Some(format!("{remaining_secs}s left"));
    }
    let mins = remaining_secs / 60;
    let secs = remaining_secs % 60;
    Some(format!("{mins}m {secs:02}s left"))
}

pub fn format_approval_args_preview(tool_name: &str, arguments: &serde_json::Value) -> String {
    if tool_name == "bash" {
        arguments
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| format!("$ {c}"))
            .unwrap_or_else(|| arguments.to_string())
    } else {
        serde_json::to_string_pretty(arguments).unwrap_or_else(|_| arguments.to_string())
    }
}

pub fn truncate_preview(text: &str, max_chars: usize) -> (String, bool) {
    let count = text.chars().count();
    if count <= max_chars {
        (text.to_string(), false)
    } else {
        let mut s: String = text.chars().take(max_chars).collect();
        s.push('…');
        (s, true)
    }
}

pub fn is_timed_out_note(note: Option<&str>) -> bool {
    matches!(note.map(str::trim), Some("Timed out"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(
        id: &str,
        space_id: &str,
        urgency: UserInboxUrgency,
        kind: UserInboxKind,
        status: UserInboxStatus,
        created_at: &str,
    ) -> UserInboxItem {
        UserInboxItem::new(
            id.to_string(),
            space_id.to_string(),
            Some("Test Space".to_string()),
            Some("🧪".to_string()),
            Some("bot-1".to_string()),
            Some("sess-1".to_string()),
            format!("Title {id}"),
            format!("Summary {id}"),
            kind,
            urgency,
            status,
            Some("ti://page/p1".to_string()),
            None,
            None,
            created_at.to_string(),
            created_at.to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn visible_items_filters_by_status_and_space_and_sorts_by_urgency() {
        let mut state = UserInboxState::default();
        state.replace_items(
            vec![
                sample_item(
                    "low",
                    "sp-a",
                    UserInboxUrgency::Low,
                    UserInboxKind::Action,
                    UserInboxStatus::Open,
                    "2026-12-29T10:00:00Z",
                ),
                sample_item(
                    "urgent",
                    "sp-b",
                    UserInboxUrgency::Urgent,
                    UserInboxKind::Approval,
                    UserInboxStatus::Open,
                    "2026-12-29T09:00:00Z",
                ),
                sample_item(
                    "high-older",
                    "sp-a",
                    UserInboxUrgency::High,
                    UserInboxKind::Decision,
                    UserInboxStatus::Open,
                    "2026-12-29T08:00:00Z",
                ),
                sample_item(
                    "done",
                    "sp-a",
                    UserInboxUrgency::Normal,
                    UserInboxKind::Review,
                    UserInboxStatus::Done,
                    "2026-12-29T11:00:00Z",
                ),
                sample_item(
                    "dismissed",
                    "sp-b",
                    UserInboxUrgency::Low,
                    UserInboxKind::Credentials,
                    UserInboxStatus::Dismissed,
                    "2026-12-29T12:00:00Z",
                ),
            ],
            3,
        );

        let open_ids: Vec<&str> = state.visible_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(open_ids, vec!["urgent", "high-older", "low"]);

        state.space_filter = Some("sp-a".to_string());
        let sp_a_ids: Vec<&str> = state.visible_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(sp_a_ids, vec!["high-older", "low"]);
        assert_eq!(state.count_for_filter(UserInboxStatusFilter::Open), 2);
        assert_eq!(state.count_for_filter(UserInboxStatusFilter::Resolved), 1);

        state.space_filter = None;
        state.status_filter = UserInboxStatusFilter::Resolved;
        let resolved_ids: Vec<&str> = state.visible_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(resolved_ids, vec!["dismissed", "done"]);
    }

    #[test]
    fn badge_and_label_helpers_return_expected_values() {
        assert_eq!(urgency_label(&UserInboxUrgency::Urgent), "Urgent");
        assert_eq!(urgency_tone(&UserInboxUrgency::Urgent), UrgencyTone::Violet);
        assert_eq!(urgency_label(&UserInboxUrgency::High), "High");
        assert_eq!(urgency_tone(&UserInboxUrgency::High), UrgencyTone::Amber);
        assert_eq!(urgency_label(&UserInboxUrgency::Normal), "Normal");
        assert_eq!(urgency_tone(&UserInboxUrgency::Normal), UrgencyTone::Subtle);
        assert_eq!(urgency_label(&UserInboxUrgency::Low), "Low");
        assert_eq!(urgency_tone(&UserInboxUrgency::Low), UrgencyTone::Muted);

        assert_eq!(kind_label(&UserInboxKind::Decision), "Decision");
        assert_eq!(kind_label(&UserInboxKind::Approval), "Approval");
        assert_eq!(kind_label(&UserInboxKind::Credentials), "Credentials");
        assert_eq!(kind_label(&UserInboxKind::Review), "Review");
        assert_eq!(kind_label(&UserInboxKind::Action), "Action");

        assert_eq!(status_label(&UserInboxStatus::Open), "Open");
        assert_eq!(status_label(&UserInboxStatus::Done), "Done");
        assert_eq!(status_label(&UserInboxStatus::Dismissed), "Dismissed");

        assert_eq!(link_button_label("horsie://page/abc-123"), "Open Page");
        assert_eq!(link_button_label("horsie://issue/HorsieDev/120"), "Open Issue");
        assert_eq!(link_button_label("horsie://session/sess-1"), "Open Chat");
        assert_eq!(link_button_label("horsie://space/sp-1"), "Open Space");
        assert_eq!(
            link_button_label("horsie://settings/secrets?space=sp-1&name=github.token"),
            "Open Secrets"
        );
        assert_eq!(link_button_label("ti://settings/secrets?name=a.b"), "Open Secrets");
        assert_eq!(link_button_label("HORSIE://Settings/Secrets"), "Open Secrets");
        assert_eq!(link_button_label("horsie://settings/secretsx"), "Open Link");
        // Legacy ti:// links also map cleanly
        assert_eq!(link_button_label("ti://page/abc-123"), "Open Page");
        assert_eq!(link_button_label("ti://issue/HorsieDev/120"), "Open Issue");
        assert_eq!(link_button_label("ti://session/sess-1"), "Open Chat");
        assert_eq!(link_button_label("ti://space/sp-1"), "Open Space");
        assert_eq!(link_button_label("https://example.com"), "Open Link");
    }

    #[test]
    fn upsert_item_and_note_draft_updates_state() {
        let mut state = UserInboxState::default();
        let item = sample_item(
            "a",
            "sp-a",
            UserInboxUrgency::High,
            UserInboxKind::Decision,
            UserInboxStatus::Open,
            "2026-12-29T10:00:00Z",
        );
        state.replace_items(vec![item.clone()], 1);
        assert_eq!(state.open_count, 1);

        let mut resolved = item;
        resolved.status = UserInboxStatus::Done;
        resolved.resolution_note = Some("Ship it!".to_string());
        resolved.resolved_at = Some("2026-12-29T10:05:00Z".to_string());
        state.upsert_item(resolved);
        assert_eq!(state.open_count, 0);
        assert!(state.visible_items().is_empty());

        state.status_filter = UserInboxStatusFilter::Resolved;
        assert_eq!(state.visible_items().len(), 1);
        assert_eq!(
            state.visible_items()[0].resolution_note.as_deref(),
            Some("Ship it!")
        );

        assert_eq!(UserInboxStatusFilter::Open.as_str(), "open");
        assert_eq!(UserInboxStatusFilter::Resolved.as_str(), "resolved");
    }

    #[test]
    fn clear_space_filter_if_missing_resets_stale_filter() {
        let mut state = UserInboxState::default();
        state.space_filter = Some("deleted".to_string());
        assert!(state.clear_space_filter_if_missing(&["sp-1".to_string()]));
        assert_eq!(state.space_filter, None);

        state.space_filter = Some("sp-1".to_string());
        assert!(!state.clear_space_filter_if_missing(&["sp-1".to_string()]));
        assert_eq!(state.space_filter.as_deref(), Some("sp-1"));
    }

    #[test]
    fn has_open_urgent_checks_only_open_urgent_items() {
        let mut state = UserInboxState::default();
        assert!(!state.has_open_urgent());

        state.replace_items(
            vec![
                sample_item(
                    "high",
                    "sp-a",
                    UserInboxUrgency::High,
                    UserInboxKind::Decision,
                    UserInboxStatus::Open,
                    "2026-12-29T10:00:00Z",
                ),
                sample_item(
                    "resolved-urgent",
                    "sp-a",
                    UserInboxUrgency::Urgent,
                    UserInboxKind::Approval,
                    UserInboxStatus::Done,
                    "2026-12-29T10:01:00Z",
                ),
            ],
            1,
        );
        assert!(!state.has_open_urgent());

        state.upsert_item(sample_item(
            "open-urgent",
            "sp-a",
            UserInboxUrgency::Urgent,
            UserInboxKind::Action,
            UserInboxStatus::Open,
            "2026-12-29T10:02:00Z",
        ));
        assert!(state.has_open_urgent());
    }

    #[test]
    fn should_show_urgency_pill_only_for_urgent_and_high() {
        assert!(should_show_urgency_pill(&UserInboxUrgency::Urgent));
        assert!(should_show_urgency_pill(&UserInboxUrgency::High));
        assert!(!should_show_urgency_pill(&UserInboxUrgency::Normal));
        assert!(!should_show_urgency_pill(&UserInboxUrgency::Low));
    }

    #[test]
    fn format_remaining_countdown_handles_minutes_seconds_and_expired() {
        let now = DateTime::parse_from_rfc3339("2026-12-30T19:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            format_remaining_countdown("2026-12-30T19:08:42Z", now).as_deref(),
            Some("8m 42s left")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T19:01:05Z", now).as_deref(),
            Some("1m 05s left")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T19:00:42Z", now).as_deref(),
            Some("42s left")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T19:00:00Z", now).as_deref(),
            Some("Timed out")
        );
        assert_eq!(
            format_remaining_countdown("2026-12-30T18:59:10Z", now).as_deref(),
            Some("Timed out")
        );
        assert_eq!(format_remaining_countdown("not-a-timestamp", now), None);
    }

    #[test]
    fn approval_preview_and_timed_out_note_helpers() {
        assert_eq!(
            format_approval_args_preview("bash", &serde_json::json!({"command": "echo hi"})),
            "$ echo hi"
        );
        assert_eq!(
            format_approval_args_preview("write_file", &serde_json::json!({"path": "a.txt"})),
            "{\n  \"path\": \"a.txt\"\n}"
        );
        assert_eq!(truncate_preview("short", 10), ("short".to_string(), false));
        assert_eq!(truncate_preview("abcdef", 3), ("abc…".to_string(), true));
        assert!(is_timed_out_note(Some("Timed out")));
        assert!(is_timed_out_note(Some("  Timed out  ")));
        assert!(!is_timed_out_note(Some("Approved later")));
        assert!(!is_timed_out_note(None));
    }

    #[test]
    fn inline_question_and_approval_ephemeral_state_clears_on_dismiss() {
        let mut state = UserInboxState::default();
        let mut item = sample_item(
            "q1",
            "sp-a",
            UserInboxUrgency::High,
            UserInboxKind::Decision,
            UserInboxStatus::Open,
            "2026-12-30T19:00:00Z",
        );
        item.pending_question = Some(horsie_api::sessions::QuestionRequest::new(
            "req-q1".to_string(),
            "sess-1".to_string(),
            "tc-1".to_string(),
            "Pick one".to_string(),
            vec![],
            false,
            true,
        ));
        item.item_type = Some(UserInboxItemType::Question);
        item.questions = Some(vec![question("answer", false, true, &["a", "b"], None)]);
        state.replace_items(vec![item.clone()], 1);
        assert_eq!(prompt_kind(&item), PromptKind::AskUser);

        let q = item.questions.clone().unwrap()[0].clone();
        state.form_mut("q1").unwrap().toggle(&q, "a");
        state.toggle_approval_expanded("q1");
        state.submitting_item_ids.insert("q1".to_string());
        state.item_errors.insert("q1".to_string(), "boom".to_string());
        state.active_note = Some(FormTarget::Inbox("q1".to_string()));
        state.focused_item_id = Some("q1".to_string());

        item.status = UserInboxStatus::Dismissed;
        item.pending_question = None;
        item.resolution_note = Some("Answered".to_string());
        state.upsert_item(item);

        assert!(!state.expanded_approval_ids.contains("q1"));
        assert!(state.forms.is_empty());
        assert!(state.item_errors.is_empty());
        assert!(!state.submitting_item_ids.contains("q1"));
        assert_eq!(state.active_note, None);
        assert_eq!(state.focused_item_id, None);
    }

    fn question(
        id: &str,
        multi: bool,
        allow_other: bool,
        options: &[&str],
        default: Option<&[&str]>,
    ) -> UserInboxQuestion {
        UserInboxQuestion::new(
            id.to_string(),
            format!("Prompt {id}?"),
            options
                .iter()
                .map(|o| UserInboxQuestionOption::new(o.to_string(), o.to_uppercase(), None))
                .collect(),
            multi,
            allow_other,
            default.map(|d| d.iter().map(|s| s.to_string()).collect()),
        )
    }

    fn answer(qid: &str, ids: &[&str], other: Option<&str>) -> UserInboxAnswer {
        UserInboxAnswer::new(
            qid.to_string(),
            ids.iter().map(|s| s.to_string()).collect(),
            ids.iter().map(|s| s.to_uppercase()).collect(),
            other.map(str::to_string),
            None,
        )
    }

    fn v2_item(id: &str, item_type: UserInboxItemType, questions: Vec<UserInboxQuestion>) -> UserInboxItem {
        let mut item = sample_item(
            id,
            "sp-a",
            UserInboxUrgency::Normal,
            UserInboxKind::Decision,
            UserInboxStatus::Open,
            "2027-01-01T10:00:00Z",
        );
        item.item_type = Some(item_type);
        item.questions = Some(questions);
        item.answers = Some(vec![]);
        item
    }

    #[test]
    fn prompt_kind_classifies_items() {
        let mut item = sample_item(
            "x",
            "sp",
            UserInboxUrgency::Normal,
            UserInboxKind::Review,
            UserInboxStatus::Open,
            "2027-01-01T00:00:00Z",
        );
        assert_eq!(prompt_kind(&item), PromptKind::PreV2);
        item.item_type = Some(UserInboxItemType::Fyi);
        assert_eq!(prompt_kind(&item), PromptKind::Fyi);
        assert_eq!(PromptKind::Fyi.badge(&item), "FYI");
        item.item_type = Some(UserInboxItemType::Question);
        assert_eq!(prompt_kind(&item), PromptKind::Question);
        item.dedup_key = Some("approval:r1".to_string());
        assert_eq!(prompt_kind(&item), PromptKind::Approval);
        assert!(PromptKind::Approval.is_system());
        assert_eq!(PromptKind::Approval.note_policy(), NotePolicy::DenyReason);
        item.dedup_key = Some("question:r1".to_string());
        assert_eq!(prompt_kind(&item), PromptKind::AskUser);
        assert_eq!(PromptKind::AskUser.note_policy(), NotePolicy::None);
        item.legacy = Some(true);
        assert_eq!(prompt_kind(&item), PromptKind::Legacy);
        assert_eq!(PromptKind::Legacy.badge(&item), "Review");
    }

    #[test]
    fn form_preselects_defaults_and_gates_completeness() {
        let db = question("db", false, false, &["pg", "sqlite"], Some(&["pg", "sqlite"]));
        let targets = question("targets", true, true, &["mac", "win", "linux"], None);
        let qs = vec![db.clone(), targets.clone()];
        let mut form = QuestionForm::new(&qs, &[]);
        // Single-select keeps only the first default.
        assert_eq!(form.drafts["db"].option_ids, vec!["pg"]);
        assert!(!form.is_complete(&qs, &[]));
        assert!(form.can_save_partial(&qs, &[]));
        assert_eq!(form.answered_draft_count(&qs), (1, 2));

        form.toggle(&targets, "mac");
        form.toggle(&targets, "linux");
        form.drafts.get_mut("targets").unwrap().other_text = "  BSD ".to_string();
        assert!(form.is_complete(&qs, &[]));
        assert!(!form.can_save_partial(&qs, &[]));
        let inputs = form.answer_inputs(&qs, &[]);
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].question_id, "db");
        assert_eq!(inputs[0].option_ids, vec!["pg"]);
        assert_eq!(inputs[0].other_text, None);
        assert_eq!(inputs[1].option_ids, vec!["mac", "linux"]);
        assert_eq!(inputs[1].other_text.as_deref(), Some("BSD"));

        // Single-select toggles like a radio that can be cleared.
        form.toggle(&db, "sqlite");
        assert_eq!(form.drafts["db"].option_ids, vec!["sqlite"]);
        form.toggle(&db, "sqlite");
        assert!(form.drafts["db"].option_ids.is_empty());
        assert!(!form.is_complete(&qs, &[]));
    }

    #[test]
    fn saved_answers_collapse_count_as_answered_and_can_be_changed() {
        let db = question("db", false, false, &["pg", "sqlite"], None);
        let targets = question("targets", true, true, &["mac", "win"], None);
        let qs = vec![db.clone(), targets.clone()];
        let saved = vec![answer("db", &["pg"], None)];
        let mut form = QuestionForm::new(&qs, &saved);
        assert!(!form.drafts.contains_key("db"));
        form.toggle(&targets, "win");
        assert!(form.is_complete(&qs, &saved));
        // Only the new answer is sent.
        assert_eq!(form.answer_inputs(&qs, &saved).len(), 1);

        form.edit_saved(&db, &saved[0]);
        assert_eq!(form.drafts["db"].option_ids, vec!["pg"]);
        form.keep_saved("db");
        assert!(!form.drafts.contains_key("db"));

        // A partial save drops the saved drafts so they collapse.
        let mut partial = QuestionForm::new(&qs, &[]);
        partial.toggle(&db, "sqlite");
        let inputs = partial.answer_inputs(&qs, &[]);
        partial.drop_saved(&inputs);
        assert!(!partial.drafts.contains_key("db"));
        assert!(partial.drafts.contains_key("targets"));
    }

    #[test]
    fn digits_pick_options_of_the_active_question() {
        let db = question("db", false, false, &["pg", "sqlite"], Some(&["pg"]));
        let targets = question("targets", true, false, &["mac", "win", "linux"], None);
        let qs = vec![db.clone(), targets.clone()];
        let mut form = QuestionForm::new(&qs, &[]);
        // First unanswered question is "targets" (db has its default).
        assert_eq!(form.active_question(&qs).map(|q| q.id.as_str()), Some("targets"));
        assert!(form.pick_by_number(&qs, 3));
        assert_eq!(form.drafts["targets"].option_ids, vec!["linux"]);
        // Out of range and 0 are ignored.
        assert!(!form.pick_by_number(&qs, 4));
        assert!(!form.pick_by_number(&qs, 0));
        // Focus on db: 2 picks SQLite.
        form.focused_question = Some("db".to_string());
        assert!(form.pick_by_number(&qs, 2));
        assert_eq!(form.drafts["db"].option_ids, vec!["sqlite"]);
        assert_eq!(form.focused_question.as_deref(), Some("db"));
    }

    #[test]
    fn approval_note_is_sent_only_with_deny_and_maps_to_decisions() {
        let qs = vec![approval_question()];
        let mut form = QuestionForm::new(&qs, &[]);
        form.note = " use staging ".to_string();
        form.toggle(&qs[0], "allow_once");
        assert_eq!(form.note_for_submit(NotePolicy::DenyReason), None);
        assert_eq!(
            approval_decision_from_answers(&form.answer_inputs(&qs, &[]), None),
            Some(horsie_core::ApprovalDecision::AllowOnce)
        );
        form.toggle(&qs[0], "deny");
        let note = form.note_for_submit(NotePolicy::DenyReason);
        assert_eq!(note.as_deref(), Some("use staging"));
        assert_eq!(
            approval_decision_from_answers(&form.answer_inputs(&qs, &[]), note),
            Some(horsie_core::ApprovalDecision::Deny("use staging".to_string()))
        );
        assert_eq!(
            approval_decision_from_answers(&[], None),
            None
        );
        // Optional notes need the note field opened; ask_user never sends one.
        form.note_open = false;
        assert_eq!(form.note_for_submit(NotePolicy::Optional), None);
        form.note_open = true;
        assert_eq!(form.note_for_submit(NotePolicy::Optional).as_deref(), Some("use staging"));
        assert_eq!(form.note_for_submit(NotePolicy::None), None);
    }

    #[test]
    fn answer_summary_and_submit_errors() {
        assert_eq!(answer_summary(&answer("t", &["mac"], Some("BSD"))), "MAC, Other: BSD");
        assert_eq!(answer_summary(&answer("f", &[], Some("because"))), "because");
        assert_eq!(answer_summary(&answer("f", &[], None)), "Answered");

        let conflict = horsie_client::ClientError::Api {
            status: 409,
            code: "conflict".into(),
            message: "gone".into(),
        };
        assert_eq!(SubmitError::from_client(&conflict), SubmitError::Conflict);
        let bad = horsie_client::ClientError::Api {
            status: 400,
            code: "bad".into(),
            message: "Pick one option".into(),
        };
        assert_eq!(
            SubmitError::from_client(&bad),
            SubmitError::Other("Pick one option".to_string())
        );
        let offline = horsie_client::ClientError::Transport("refused".into());
        assert_eq!(SubmitError::from_client(&offline), SubmitError::Offline);

        let mut state = UserInboxState::default();
        state.record_item_error("i1", "Deploy", SubmitError::Conflict);
        assert_eq!(state.item_errors["i1"], CONFLICT_MESSAGE);
        assert!(state.notice.as_deref().unwrap().contains("Already answered elsewhere"));
    }

    #[test]
    fn keyboard_target_prefers_focused_open_item_and_forms_are_pruned() {
        let db = question("db", false, false, &["pg", "sqlite"], None);
        let a = v2_item("a", UserInboxItemType::Question, vec![db.clone()]);
        let mut b = v2_item("b", UserInboxItemType::Question, vec![db.clone()]);
        b.created_at = "2027-01-01T11:00:00Z".to_string();
        let mut state = UserInboxState::default();
        state.replace_items(vec![a.clone(), b.clone()], 2);
        // No card picked yet: keys do nothing.
        assert_eq!(state.keyboard_item_id(), None);
        state.focused_item_id = Some("a".to_string());
        assert_eq!(state.keyboard_item_id().as_deref(), Some("a"));

        state.form_mut("a").unwrap().toggle(&db, "pg");
        assert!(state.forms.contains_key(&FormTarget::Inbox("a".to_string())));
        let mut a_done = a;
        a_done.status = UserInboxStatus::Done;
        state.replace_items(vec![a_done, b], 1);
        assert!(state.forms.is_empty());
        // The answered card no longer takes keys, and nothing else is picked for the user.
        assert_eq!(state.keyboard_item_id(), None);
        assert!(state.form_mut("a").is_none());
    }

    #[test]
    fn form_resets_when_questions_change_and_other_collapse_discards_text() {
        let db = question("db", false, true, &["pg", "sqlite"], None);
        let mut item = v2_item("a", UserInboxItemType::Question, vec![db.clone()]);
        let mut state = UserInboxState::default();
        state.replace_items(vec![item.clone()], 1);
        state.form_mut("a").unwrap().toggle(&db, "pg");

        // Re-posted with a different question: the stale draft is replaced.
        let other = question("other", false, false, &["x", "y"], None);
        item.questions = Some(vec![other.clone()]);
        state.upsert_item(item);
        let form = state.form_mut("a").unwrap();
        assert!(form.drafts.contains_key("other"));
        assert!(!form.drafts.contains_key("db"));

        let mut form = QuestionForm::new(&[db.clone()], &[]);
        assert_eq!(form.toggle_other("db"), Some(true));
        form.drafts.get_mut("db").unwrap().other_text = "FreeBSD".to_string();
        assert_eq!(form.toggle_other("db"), Some(false));
        assert!(form.drafts["db"].other_text.is_empty());
        assert!(form.answer_inputs(&[db], &[]).is_empty());
    }

    #[test]
    fn instant_modes_match_web() {
        let single = question("answer", false, false, &["yes", "no"], None);
        let multi = question("answer", true, false, &["a", "b"], None);
        let other = question("answer", false, true, &["a", "b"], None);
        assert_eq!(instant_mode(PromptKind::Approval, &[approval_question()]), Some(InstantMode::Approval));
        assert_eq!(instant_mode(PromptKind::Legacy, &[single.clone()]), Some(InstantMode::Legacy));
        assert_eq!(instant_mode(PromptKind::AskUser, &[single.clone()]), Some(InstantMode::Single));
        assert_eq!(instant_mode(PromptKind::AskUser, &[multi]), None);
        assert_eq!(instant_mode(PromptKind::AskUser, &[other]), None);
        assert_eq!(instant_mode(PromptKind::AskUser, &[single.clone(), single.clone()]), None);
        assert_eq!(instant_mode(PromptKind::Question, &[single]), None);
    }

    #[test]
    fn approval_keys_allow_at_once_and_deny_asks_first() {
        let qs = vec![approval_question()];
        let mut form = QuestionForm::new(&qs, &[]);
        let act = |form: &QuestionForm, key: &str| {
            key_action(PromptKind::Approval, &qs, form, key, false, false)
        };
        assert_eq!(act(&form, "1"), KeyAction::Choose(APPROVAL_OPTION_ALLOW_ONCE.to_string()));
        assert_eq!(act(&form, "2"), KeyAction::Choose(APPROVAL_OPTION_ALLOW_SESSION.to_string()));
        assert_eq!(act(&form, "3"), KeyAction::OpenDeny);
        assert_eq!(act(&form, "4"), KeyAction::None);
        // Enter alone never sends a choice on a one-step prompt...
        assert_eq!(act(&form, "enter"), KeyAction::None);
        // ...but confirms a deny once the reason field is open.
        form.deny_open = true;
        assert_eq!(act(&form, "enter"), KeyAction::ConfirmDeny);
        // With the deny box open, digits do nothing (no Allow behind the user's back).
        for key in ["1", "2", "3"] {
            assert_eq!(act(&form, key), KeyAction::None, "key {key}");
        }
        form.deny_open = false;
        assert_eq!(act(&form, "1"), KeyAction::Choose(APPROVAL_OPTION_ALLOW_ONCE.to_string()));
    }

    #[test]
    fn one_answer_in_flight_per_item() {
        let mut state = UserInboxState::default();
        assert!(state.begin_submit("a"));
        // A double click / repeated key while the first answer is in flight sends nothing.
        assert!(!state.begin_submit("a"));
        assert!(state.begin_submit("b"));
        state.submitting_item_ids.remove("a");
        assert!(state.begin_submit("a"));
    }

    #[test]
    fn approval_not_delivered_clears_that_sessions_forms_and_note_binding() {
        let mut state = UserInboxState::default();
        let mine = FormTarget::ChatApproval("s1".to_string(), "r1".to_string());
        let other = FormTarget::ChatApproval("s2".to_string(), "r9".to_string());
        let qs = vec![approval_question()];
        state.forms.insert(mine.clone(), QuestionForm::new(&qs, &[]));
        state.forms.insert(other.clone(), QuestionForm::new(&qs, &[]));
        state.active_note = Some(mine.clone());

        let notice = state.on_approval_not_delivered("s1");
        assert!(notice.contains(CONFLICT_MESSAGE));
        assert!(!state.forms.contains_key(&mine));
        assert!(state.forms.contains_key(&other));
        assert_eq!(state.active_note, None);

        // Another session's note binding is left alone.
        state.active_note = Some(other.clone());
        state.on_approval_not_delivered("s1");
        assert_eq!(state.active_note, Some(other));
    }

    #[test]
    fn keys_typed_in_a_text_field_never_choose_options() {
        // Covers the chat composer too: the approval card only gets keys while it has focus,
        // and any focused text field (composer, note, Other…, deny reason) keeps its keys.
        let qs = vec![approval_question()];
        let form = QuestionForm::new(&qs, &[]);
        for key in ["1", "2", "3", "enter"] {
            assert_eq!(
                key_action(PromptKind::Approval, &qs, &form, key, true, false),
                KeyAction::None,
                "key {key}"
            );
        }
        let db = question("db", false, false, &["pg", "sqlite"], None);
        let form = QuestionForm::new(&[db.clone()], &[]);
        assert_eq!(key_action(PromptKind::Question, &[db.clone()], &form, "1", true, false), KeyAction::None);
        assert_eq!(key_action(PromptKind::Question, &[db.clone()], &form, "1", false, true), KeyAction::None);
        assert_eq!(key_action(PromptKind::Question, &[db.clone()], &form, "1", false, false), KeyAction::Pick(1));
        assert_eq!(key_action(PromptKind::Question, &[db.clone()], &form, "enter", false, false), KeyAction::Submit);
        assert_eq!(key_action(PromptKind::Fyi, &[], &form, "enter", false, false), KeyAction::Acknowledge);
        assert_eq!(key_action(PromptKind::Fyi, &[], &form, "1", false, false), KeyAction::None);
        // A lone single-select ask_user answers on the digit.
        let yn = question("answer", false, false, &["yes", "no"], None);
        let form = QuestionForm::new(&[yn.clone()], &[]);
        assert_eq!(
            key_action(PromptKind::AskUser, &[yn], &form, "2", false, false),
            KeyAction::Choose("no".to_string())
        );
    }

    #[test]
    fn untouched_default_never_overwrites_an_answer_saved_elsewhere() {
        // q1 defaults to `pg`, q2 is free text; another client saves q1 = sqlite meanwhile.
        let q1 = question("q1", false, false, &["pg", "sqlite"], Some(&["pg"]));
        let q2 = question("q2", false, true, &[], None);
        let qs = vec![q1.clone(), q2.clone()];
        let mut state = UserInboxState::default();
        state.replace_items(vec![v2_item("it", UserInboxItemType::Question, qs.clone())], 1);
        assert_eq!(state.form_mut("it").unwrap().drafts["q1"].option_ids, vec!["pg"]);
        assert!(!state.form_mut("it").unwrap().drafts["q1"].touched);

        let mut live = v2_item("it", UserInboxItemType::Question, qs.clone());
        let elsewhere = vec![answer("q1", &["sqlite"], None)];
        live.answers = Some(elsewhere.clone());
        state.upsert_item(live);

        let form = state.form_mut("it").unwrap();
        // The untouched default collapses to the saved answer.
        assert!(!form.drafts.contains_key("q1"));
        form.toggle_other("q2");
        form.drafts.get_mut("q2").unwrap().set_other_text("fast".to_string());
        assert!(form.is_complete(&qs, &elsewhere));
        let inputs = form.answer_inputs(&qs, &elsewhere);
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].question_id, "q2");
        assert_eq!(inputs[0].other_text.as_deref(), Some("fast"));

        // Even unreconciled drafts never send an untouched default over a saved answer.
        let stale = QuestionForm::new(&qs, &[]);
        assert!(stale.answer_inputs(&qs, &elsewhere).is_empty());
    }

    #[test]
    fn untouched_default_is_still_sent_when_nothing_is_saved() {
        let q1 = question("q1", false, false, &["pg", "sqlite"], Some(&["pg"]));
        let qs = vec![q1];
        let mut form = QuestionForm::new(&qs, &[]);
        form.reconcile_drafts(&qs, &[]);
        let inputs = form.answer_inputs(&qs, &[]);
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].option_ids, vec!["pg"]);
    }

    #[test]
    fn touched_drafts_survive_an_answer_saved_elsewhere() {
        let q1 = question("q1", false, true, &["pg", "sqlite"], Some(&["pg"]));
        let qs = vec![q1.clone()];
        let elsewhere = vec![answer("q1", &["sqlite"], None)];

        let mut picked = QuestionForm::new(&qs, &[]);
        picked.toggle(&q1, "sqlite");
        picked.toggle(&q1, "pg");
        picked.reconcile_drafts(&qs, &elsewhere);
        assert_eq!(picked.answer_inputs(&qs, &elsewhere)[0].option_ids, vec!["pg"]);

        let mut other = QuestionForm::new(&qs, &[]);
        other.toggle_other("q1");
        other.reconcile_drafts(&qs, &elsewhere);
        assert!(other.drafts["q1"].touched);

        let mut typed = QuestionForm::new(&qs, &[]);
        let d = typed.drafts.get_mut("q1").unwrap();
        d.set_other_text(String::new());
        assert!(!d.touched, "re-syncing the same text isn't an edit");
        d.set_other_text("mysql".to_string());
        assert!(d.touched);

        let mut changed = QuestionForm::new(&qs, &elsewhere);
        changed.edit_saved(&q1, &elsewhere[0]);
        changed.reconcile_drafts(&qs, &elsewhere);
        assert!(changed.drafts.contains_key("q1"));
    }

    #[test]
    fn repost_with_reworded_prompt_or_labels_resets_and_new_questions_get_drafts() {
        let db = question("db", false, false, &["pg", "sqlite"], None);
        let mut form = QuestionForm::new(&[db.clone()], &[]);
        form.toggle(&db, "sqlite");
        assert!(form.matches(&[db.clone()]));

        let mut reworded = db.clone();
        reworded.prompt = "Which database?".to_string();
        assert!(!form.matches(&[reworded]));
        let mut relabeled = db.clone();
        relabeled.options[0].label = "PostgreSQL".to_string();
        assert!(!form.matches(&[relabeled]));

        // A question with neither a draft nor a saved answer becomes answerable.
        let region = question("region", false, false, &["eu", "us"], None);
        let qs = vec![db.clone(), region.clone()];
        form.reconcile_drafts(&qs, &[]);
        assert!(form.drafts.contains_key("region"));
        form.toggle(&region, "us");
        assert!(form.is_complete(&qs, &[]));
        // Saved answers don't get a draft.
        let mut fresh = QuestionForm::new(&[db.clone()], &[]);
        fresh.reconcile_drafts(&qs, &[answer("region", &["eu"], None)]);
        assert!(!fresh.drafts.contains_key("region"));

        assert!(approval_not_delivered_notice().contains("Already answered elsewhere"));
    }

    #[test]
    fn locked_items_ignore_keys_while_submitting_or_timed_out() {
        let mut item = v2_item("ap", UserInboxItemType::Question, vec![approval_question()]);
        item.pending_approval = Some(horsie_api::sessions::ApprovalRequest::new(
            "r1".to_string(),
            "s1".to_string(),
            "tc".to_string(),
            "bash".to_string(),
            serde_json::json!({"command": "ls"}),
            String::new(),
            horsie_api::common::PolicyDecisionSource::Rule,
        ));
        item.expires_at = Some("2027-01-01T10:10:00Z".to_string());
        let mut state = UserInboxState::default();
        state.replace_items(vec![item], 1);
        let before = DateTime::parse_from_rfc3339("2027-01-01T10:05:00Z").unwrap().with_timezone(&Utc);
        let after = DateTime::parse_from_rfc3339("2027-01-01T10:11:00Z").unwrap().with_timezone(&Utc);
        assert!(!state.is_item_locked("ap", before));
        assert!(state.is_item_locked("ap", after));
        state.submitting_item_ids.insert("ap".to_string());
        assert!(state.is_item_locked("ap", before));
    }

    #[test]
    fn active_question_shifts_and_preserves_next_draft_on_dismiss() {
        let mut state = UserInboxState::default();
        let make_q = |id: &str, created_at: &str| {
            let mut item = sample_item(
                id,
                "sp-a",
                UserInboxUrgency::High,
                UserInboxKind::Decision,
                UserInboxStatus::Open,
                created_at,
            );
            item.pending_question = Some(horsie_api::sessions::QuestionRequest::new(
                format!("req-{id}"),
                "sess-1".to_string(),
                format!("tc-{id}"),
                format!("Prompt {id}"),
                vec![],
                false,
                true,
            ));
            item.item_type = Some(UserInboxItemType::Question);
            item.questions = Some(vec![question("answer", false, true, &[], None)]);
            item
        };

        let mut q1 = make_q("q1", "2026-12-30T19:00:00Z");
        let q2 = make_q("q2", "2026-12-30T19:01:00Z");
        state.replace_items(vec![q1.clone(), q2], 2);
        let q = question("answer", false, true, &[], None);
        state.form_mut("q1").unwrap().drafts.get_mut("answer").unwrap().other_text =
            "draft for q1".to_string();
        state.form_mut("q2").unwrap().drafts.get_mut("answer").unwrap().other_text =
            "draft for q2".to_string();
        let t1 = FormTarget::Inbox("q1".to_string());
        state.active_other = Some((t1.clone(), q.id.clone()));
        state.synced_other = Some((t1, q.id.clone()));

        q1.status = UserInboxStatus::Dismissed;
        q1.pending_question = None;
        state.upsert_item(q1);

        assert_eq!(state.active_other, None);
        assert_eq!(state.synced_other, None);
        assert!(!state.forms.contains_key(&FormTarget::Inbox("q1".to_string())));
        assert_eq!(
            state.forms[&FormTarget::Inbox("q2".to_string())].drafts["answer"].other_text,
            "draft for q2"
        );
    }
}
