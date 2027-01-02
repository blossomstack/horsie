//! Settings → Secrets (#HorsieDev/262): the MCP credential store.
//!
//! Values are write-only. The value input is masked and cleared as soon as it is submitted, and
//! also when the secret, space, or view changes (an unsubmitted value is discarded). A submitted
//! value only lives in the request future; it is never kept in app state or logged.

use super::*;
use horsie_api::secrets::{
    McpSecret, McpSecretAuditEntry, McpSecretListResponse, SetMcpSecretCommandRequest,
    SetMcpSecretValueRequest, TestMcpSecretResponse, UpsertMcpSecretRequest,
};
use horsie_client::{ClientError, ClientResult};
use horsie_extensions::{McpSecretIssue, SecretErrorCode};
use std::future::Future;

/// Minimum value length accepted by the server (shorter values can't be redacted reliably).
const MIN_VALUE_LEN: usize = 8;
/// The server reconnects affected MCP servers in the background; refetch again after this.
const STATUS_REFETCH_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
/// Entries shown under "Recent changes".
const RECENT_CHANGES: usize = 20;
/// Entries shown in a secret's "History".
const HISTORY_ENTRIES: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum SecretSourceMode {
    #[default]
    Value,
    Command,
}

/// One independently saved part of the editor, reloaded from the server after its own save
/// without touching unsaved edits in the other parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormSection {
    Meta,
    Command,
}

pub(super) struct SecretsPage {
    /// Space whose secrets are shown (defaults to the active space).
    space_id: Option<String>,
    secrets: Vec<McpSecret>,
    value_store: String,
    recent: Vec<McpSecretAuditEntry>,
    selected: Option<String>,
    /// Secret whose data is loaded into the form inputs; `None` reloads on the next list.
    form_for: Option<String>,
    /// Section (of the named secret) to reload from the next list after it was saved.
    pending_reload: Option<(String, FormSection)>,
    history_open: bool,
    history: Option<Vec<McpSecretAuditEntry>>,
    history_error: Option<String>,
    loading: bool,
    load_error: Option<String>,
    seq: RequestSeq,
    busy: bool,
    feedback: Option<(String, bool)>,
    test_result: Option<(String, TestMcpSecretResponse)>,
    mode: SecretSourceMode,
    allow_plain_http: bool,
    allow_stdio_env: bool,
    adding: bool,
    description_input: Entity<InputState>,
    origin_input: Entity<InputState>,
    value_input: Entity<InputState>,
    argv_input: Entity<TextareaState>,
    env_input: Entity<TextareaState>,
    timeout_input: Entity<InputState>,
    ttl_input: Entity<InputState>,
    new_name_input: Entity<InputState>,
    new_description_input: Entity<InputState>,
}

fn text_input(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<TiApp>,
) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
}

impl SecretsPage {
    pub(super) fn new(window: &mut Window, cx: &mut Context<TiApp>) -> Self {
        Self {
            space_id: None,
            secrets: Vec::new(),
            value_store: String::new(),
            recent: Vec::new(),
            selected: None,
            form_for: None,
            pending_reload: None,
            history_open: false,
            history: None,
            history_error: None,
            loading: false,
            load_error: None,
            seq: RequestSeq::default(),
            busy: false,
            feedback: None,
            test_result: None,
            mode: SecretSourceMode::Value,
            allow_plain_http: false,
            allow_stdio_env: false,
            adding: false,
            description_input: text_input("What this secret is for", window, cx),
            origin_input: text_input("https://api.example.com", window, cx),
            value_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Paste the value (at least 8 characters)")
                    .masked(true)
            }),
            argv_input: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(3, 8)
                    .placeholder("One argument per line, e.g.\nop\nread\nop://vault/item/token")
            }),
            env_input: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(2, 6)
                    .placeholder("One per line: ENV_NAME=secret.name")
            }),
            timeout_input: text_input("10", window, cx),
            ttl_input: text_input("300", window, cx),
            new_name_input: text_input("Name, e.g. github.token", window, cx),
            new_description_input: text_input("Description (optional)", window, cx),
        }
    }

    fn selected_secret(&self) -> Option<&McpSecret> {
        let name = self.selected.as_deref()?;
        self.secrets.iter().find(|s| s.name == name)
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Short human hint for a secret error code (see `SecretErrorCode::describe`).
pub(super) fn secret_code_hint(code: &str) -> String {
    SecretErrorCode::parse(code)
        .map(|c| c.describe())
        .unwrap_or_else(|| code.to_string())
}

fn client_error_message(err: ClientError) -> String {
    match err {
        ClientError::Api { message, .. } => message,
        other => other.to_string(),
    }
}

/// Parses `horsie://settings/secrets?space=<id>&name=<name>` (navigation only).
/// Uses the same predicate as the inbox button label, so label and routing always agree.
pub(super) fn parse_secrets_settings_uri(url: &str) -> Option<(Option<String>, Option<String>)> {
    let trimmed = url.trim();
    let prefix_len = crate::user_inbox::secrets_settings_link_prefix_len(trimmed)?;
    let rest = trimmed[prefix_len..].split('#').next().unwrap_or("");
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    if !path.trim_matches('/').is_empty() {
        return None;
    }
    let mut space = None;
    let mut name = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value).trim().to_string();
        if value.is_empty() {
            continue;
        }
        match key {
            "space" => space = Some(value),
            "name" => name = Some(value),
            _ => {}
        }
    }
    Some((space, name))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Canonical origin (`https://host:443`) of an MCP server URL, to suggest when unbound. Uses the
/// server's own parser so the suggestion is exactly what it would bind.
pub(super) fn suggest_origin(url: &str) -> Option<String> {
    horsie_extensions::parse_secret_origin(url)
        .ok()
        .map(|o| o.canonical())
}

/// `KEY=secret.name` lines for the env editor, from `commandEnvRefs` (keys sorted; a key
/// without a known reference is left as `KEY=` for the user to fill in).
fn env_lines(secret: &McpSecret) -> String {
    let refs = secret.command_env_refs.clone().unwrap_or_default();
    let mut keys: Vec<String> = secret
        .command_env_keys
        .clone()
        .unwrap_or_else(|| refs.keys().cloned().collect());
    for k in refs.keys() {
        if !keys.contains(k) {
            keys.push(k.clone());
        }
    }
    keys.sort();
    keys.into_iter()
        .map(|k| {
            let name = refs.get(&k).cloned().unwrap_or_default();
            format!("{k}={name}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_argv(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parses `KEY=secret.name` lines into `{KEY: "{{secret:secret.name}}"}`.
pub(super) fn parse_env_lines(text: &str) -> Result<HashMap<String, String>, String> {
    let mut env = HashMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some((key, name)) = line.split_once('=') else {
            return Err(format!("Env line `{line}` must look like KEY=secret.name."));
        };
        let key = key.trim();
        let name = name.trim();
        let name = name
            .strip_prefix("{{secret:")
            .and_then(|n| n.strip_suffix("}}"))
            .unwrap_or(name)
            .trim();
        if key.is_empty() {
            return Err("Every env line needs a variable name (KEY=secret.name).".to_string());
        }
        if name.is_empty() {
            return Err(format!("Choose a secret for env {key} (KEY=secret.name)."));
        }
        env.insert(key.to_string(), format!("{{{{secret:{name}}}}}"));
    }
    Ok(env)
}

fn parse_secs(raw: &str, label: &str, min: u64, max: Option<u64>) -> Result<Option<u64>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    match t.parse::<u64>() {
        Ok(n) if n >= min && max.is_none_or(|m| n <= m) => Ok(Some(n)),
        _ => Err(match max {
            Some(m) => format!("{label} must be a whole number from {min} to {m}."),
            None => format!("{label} must be a whole number of at least {min}."),
        }),
    }
}

/// Metadata patch with only the changed fields, or `None` if nothing changed.
fn build_meta_update(
    secret: &McpSecret,
    description: &str,
    origin: &str,
    allow_plain_http: bool,
    allow_stdio_env: bool,
) -> Option<UpsertMcpSecretRequest> {
    let origin = origin.trim();
    let req = UpsertMcpSecretRequest {
        description: (description != secret.description).then(|| description.to_string()),
        origin: (origin != secret.origin.as_deref().unwrap_or(""))
            .then(|| origin.to_string()),
        allow_plain_http: (allow_plain_http != secret.allow_plain_http).then_some(allow_plain_http),
        allow_stdio_env: (allow_stdio_env != secret.allow_stdio_env).then_some(allow_stdio_env),
    };
    let changed = req.description.is_some()
        || req.origin.is_some()
        || req.allow_plain_http.is_some()
        || req.allow_stdio_env.is_some();
    changed.then_some(req)
}

fn format_ts(ts: &str) -> String {
    DateTime::parse_from_rfc3339(ts)
        .map(|t| t.with_timezone(&Local).format("%b %-d %H:%M").to_string())
        .unwrap_or_else(|_| ts.to_string())
}

fn value_store_label(store: Option<&str>) -> &'static str {
    if store == Some("db") {
        "horsie.db"
    } else {
        "OS keyring"
    }
}

fn source_label(secret: &McpSecret) -> String {
    match secret.source_kind.as_str() {
        "value" => format!("Value ({})", value_store_label(secret.value_store.as_deref())),
        "command" => "Command".to_string(),
        _ => "No source".to_string(),
    }
}

fn state_badge(secret: &McpSecret) -> (&'static str, StatusBadgeTone) {
    match secret.state.as_str() {
        "not_set" => ("Not set", StatusBadgeTone::Warning),
        "ok" => ("OK", StatusBadgeTone::Success),
        "error" => ("Failing", StatusBadgeTone::Error),
        _ => ("Unknown", StatusBadgeTone::Muted),
    }
}

fn state_detail(secret: &McpSecret) -> Option<String> {
    match secret.state.as_str() {
        "ok" => secret
            .last_resolved_at
            .as_deref()
            .map(|t| format!("Resolved {}", format_ts(t))),
        "error" => secret
            .error_code
            .as_deref()
            .map(|c| format!("{c}: {}", secret_code_hint(c))),
        "unknown" => Some("Not used yet".to_string()),
        _ => None,
    }
}

fn scope_label(scope_id: &str) -> String {
    if let Some(bot) = scope_id.strip_prefix("bot:") {
        format!("bot {bot}")
    } else {
        "space".to_string()
    }
}

fn audit_line(e: &McpSecretAuditEntry, with_name: bool) -> String {
    let mut line = format!("{}  ", format_ts(&e.ts));
    if with_name {
        line.push_str(&e.name);
        line.push_str("  ");
    }
    line.push_str(&e.action);
    if let Some(kind) = &e.source_kind {
        line.push_str(&format!(" ({kind})"));
    }
    line.push_str(&format!(" by {}:{}", e.actor_kind, e.actor_id));
    if !e.changed_fields.is_empty() {
        line.push_str(&format!(" · {}", e.changed_fields.join(", ")));
    }
    line
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

impl TiApp {
    /// Runs a client request on the runtime and applies the result on the UI thread.
    fn secrets_request<T, F>(
        &mut self,
        fut: F,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut TiApp, Result<T, String>, &mut Window, &mut Context<TiApp>) + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = ClientResult<T>> + Send + 'static,
    {
        let (tx, rx) = futures::channel::oneshot::channel::<Result<T, String>>();
        self.runtime.spawn(async move {
            let _ = tx.send(fut.await.map_err(client_error_message));
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update_in(cx, |app, window, cx| {
                    done(app, res, window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn secrets_client(&mut self) -> Option<TiClient> {
        let client = self.server_client.clone();
        if client.is_none() {
            self.secrets_page.feedback = Some(("Not connected to a server.".to_string(), true));
        }
        client
    }

    /// Opens Settings → Secrets, optionally on a space and secret (deep links, MCP status rows).
    pub(super) fn open_secrets_settings(
        &mut self,
        space_id: Option<String>,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = &mut self.secrets_page;
        if let Some(space_id) = space_id {
            if page.space_id.as_deref() != Some(space_id.as_str()) {
                page.secrets.clear();
                page.recent.clear();
            }
            page.space_id = Some(space_id);
        }
        page.selected = name;
        page.form_for = None;
        page.pending_reload = None;
        page.history_open = false;
        page.history = None;
        page.history_error = None;
        page.test_result = None;
        page.feedback = None;
        page.adding = false;
        self.clear_secret_value_input(window, cx);
        self.open_settings_view(Some(SettingsTab::Secrets), Some(window), cx);
    }

    pub(super) fn refresh_secrets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.secrets_page.space_id.is_none() {
            self.secrets_page.space_id = Some(self.active_space_id.clone());
        }
        let Some(space_id) = self.secrets_page.space_id.clone() else {
            return;
        };
        let Some(client) = self.server_client.clone() else {
            self.secrets_page.load_error = Some("Not connected to a server.".to_string());
            return;
        };
        self.secrets_page.loading = true;
        let seq = self.secrets_page.seq.next();
        let fut = async move {
            let list = client.list_mcp_secrets(Some(&space_id)).await?;
            let audit = client
                .list_mcp_secret_audit(Some(&space_id), None, Some(RECENT_CHANGES))
                .await
                .map(|a| a.entries)
                .unwrap_or_default();
            Ok::<(McpSecretListResponse, Vec<McpSecretAuditEntry>), ClientError>((list, audit))
        };
        self.secrets_request(fut, window, cx, move |app, res, window, cx| {
            if !app.secrets_page.seq.is_current(seq) {
                return;
            }
            let page = &mut app.secrets_page;
            page.loading = false;
            match res {
                Ok((list, audit)) => {
                    page.secrets = list.secrets;
                    page.value_store = list.value_store;
                    page.recent = audit.into_iter().take(RECENT_CHANGES).collect();
                    page.load_error = None;
                }
                Err(err) => page.load_error = Some(err),
            }
            if page.selected.is_some() && page.form_for != page.selected {
                page.pending_reload = None;
                app.load_secret_form(window, cx);
            } else if let Some((name, section)) = page.pending_reload.take() {
                // Only the section that was just saved picks up the server's canonical data.
                if page.selected.as_deref() == Some(name.as_str()) {
                    app.load_secret_section(section, window, cx);
                }
            }
        });
    }

    /// Refetches now and again after background MCP reconnects have updated statuses.
    fn refresh_secrets_soon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_secrets(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(STATUS_REFETCH_DELAY).await;
            let _ = this.update_in(cx, |app, window, cx| {
                if app.active_view == ActiveView::Settings
                    && app.settings_tab == SettingsTab::Secrets
                {
                    app.refresh_secrets(window, cx);
                }
            });
        })
        .detach();
    }

    /// Loads the selected secret into the form inputs. The value input is always left empty.
    fn load_secret_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let page = &mut self.secrets_page;
        page.form_for = Some(secret.name.clone());
        page.mode = if secret.source_kind == "command" {
            SecretSourceMode::Command
        } else {
            SecretSourceMode::Value
        };
        self.clear_secret_value_input(window, cx);
        self.load_secret_section(FormSection::Meta, window, cx);
        self.load_secret_section(FormSection::Command, window, cx);
    }

    /// Loads one section of the selected secret into its inputs, leaving the others untouched.
    fn load_secret_section(
        &mut self,
        section: FormSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let page = &mut self.secrets_page;
        match section {
            FormSection::Meta => {
                page.allow_plain_http = secret.allow_plain_http;
                page.allow_stdio_env = secret.allow_stdio_env;
                let origin = secret.origin.clone().unwrap_or_default();
                let (desc, orig) = (page.description_input.clone(), page.origin_input.clone());
                desc.update(cx, |s, cx| s.set_value(secret.description.clone(), window, cx));
                orig.update(cx, |s, cx| s.set_value(origin, window, cx));
            }
            FormSection::Command => {
                let argv = secret.command_argv.clone().unwrap_or_default().join("\n");
                let env = env_lines(&secret);
                let timeout = secret
                    .command_timeout_secs
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                let ttl = secret.command_ttl_secs.map(|v| v.to_string()).unwrap_or_default();
                let inputs = (
                    page.argv_input.clone(),
                    page.env_input.clone(),
                    page.timeout_input.clone(),
                    page.ttl_input.clone(),
                );
                inputs.0.update(cx, |s, cx| s.set_value(argv, window, cx));
                inputs.1.update(cx, |s, cx| s.set_value(env, window, cx));
                inputs.2.update(cx, |s, cx| s.set_value(timeout, window, cx));
                inputs.3.update(cx, |s, cx| s.set_value(ttl, window, cx));
            }
        }
    }

    /// Discards any typed, unsubmitted value.
    fn clear_secret_value_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.secrets_page.value_input.clone();
        if !input.read(cx).value().is_empty() {
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    /// Called every frame: an unsubmitted value never outlives the Secrets page being shown.
    pub(super) fn discard_hidden_secret_value(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.active_view == ActiveView::Settings
            && self.settings_tab == SettingsTab::Secrets
            && self.secrets_page.selected.is_some();
        if !visible {
            self.clear_secret_value_input(window, cx);
        }
    }

    fn select_secret(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let page = &mut self.secrets_page;
        page.history_open = false;
        page.history = None;
        page.test_result = None;
        page.feedback = None;
        page.history_error = None;
        page.pending_reload = None;
        if page.selected.as_deref() == Some(name.as_str()) {
            page.selected = None;
            page.form_for = None;
            self.clear_secret_value_input(window, cx);
        } else {
            page.selected = Some(name);
            page.form_for = None;
            self.load_secret_form(window, cx);
        }
        cx.notify();
    }

    fn select_secrets_space(&mut self, space_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let page = &mut self.secrets_page;
        if page.space_id.as_deref() == Some(space_id.as_str()) {
            return;
        }
        page.space_id = Some(space_id);
        page.secrets.clear();
        page.recent.clear();
        page.selected = None;
        page.form_for = None;
        page.history = None;
        page.history_open = false;
        page.history_error = None;
        page.pending_reload = None;
        page.test_result = None;
        page.feedback = None;
        page.adding = false;
        self.clear_secret_value_input(window, cx);
        self.refresh_secrets(window, cx);
        cx.notify();
    }

    /// `reload`: the section just saved, reloaded from the next list (others keep their edits).
    fn after_secret_change(
        &mut self,
        message: &str,
        reload: Option<(String, FormSection)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = &mut self.secrets_page;
        page.feedback = Some((message.to_string(), false));
        page.test_result = None;
        if reload.is_some() {
            page.pending_reload = reload;
        }
        if page.history_open {
            self.load_secret_history(window, cx);
        }
        self.refresh_secrets_soon(window, cx);
    }

    /// Runs a mutation for the selected secret and refreshes afterwards.
    fn secret_mutation<T, F>(
        &mut self,
        fut: F,
        success: &'static str,
        reload: Option<(String, FormSection)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        F: Future<Output = ClientResult<T>> + Send + 'static,
    {
        self.secrets_page.busy = true;
        self.secrets_page.feedback = None;
        self.secrets_request(fut, window, cx, move |app, res, window, cx| {
            app.secrets_page.busy = false;
            match res {
                Ok(_) => app.after_secret_change(success, reload, window, cx),
                Err(err) => app.secrets_page.feedback = Some((err, true)),
            }
        });
        cx.notify();
    }

    fn save_secret_meta(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let page = &self.secrets_page;
        let description = page.description_input.read(cx).value().to_string();
        let origin = page.origin_input.read(cx).value().to_string();
        let Some(req) = build_meta_update(
            &secret,
            &description,
            &origin,
            page.allow_plain_http,
            page.allow_stdio_env,
        ) else {
            self.secrets_page.feedback = Some(("No changes to save.".to_string(), false));
            cx.notify();
            return;
        };
        let Some(client) = self.secrets_client() else {
            return;
        };
        let (sid, name) = (secret.space_id, secret.name);
        let reload = Some((name.clone(), FormSection::Meta));
        self.secret_mutation(
            async move { client.upsert_mcp_secret(&sid, &name, &req).await },
            "Settings saved.",
            reload,
            window,
            cx,
        );
    }

    fn save_secret_value(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let value_input = self.secrets_page.value_input.clone();
        let value = value_input.read(cx).value().to_string();
        // Clear the field right away: the value only lives in the request below.
        value_input.update(cx, |s, cx| s.set_value("", window, cx));
        if value.is_empty() {
            return;
        }
        if value.len() < MIN_VALUE_LEN {
            self.secrets_page.feedback = Some((
                format!("The value must be at least {MIN_VALUE_LEN} characters."),
                true,
            ));
            cx.notify();
            return;
        }
        let Some(client) = self.secrets_client() else {
            return;
        };
        let (sid, name) = (secret.space_id, secret.name);
        let req = SetMcpSecretValueRequest { value };
        self.secret_mutation(
            async move { client.set_mcp_secret_value(&sid, &name, &req).await },
            "Value saved.",
            None,
            window,
            cx,
        );
    }

    fn save_secret_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let page = &self.secrets_page;
        let argv = parse_argv(&page.argv_input.read(cx).value());
        let env = parse_env_lines(&page.env_input.read(cx).value());
        let timeout = parse_secs(&page.timeout_input.read(cx).value(), "Timeout", 1, Some(60));
        let ttl = parse_secs(&page.ttl_input.read(cx).value(), "Cache TTL", 0, Some(86_400));
        let req = (|| {
            if argv.is_empty() {
                return Err("Enter the command, one argument per line.".to_string());
            }
            Ok(SetMcpSecretCommandRequest {
                argv,
                env: env?,
                timeout_secs: timeout?,
                ttl_secs: ttl?,
            })
        })();
        let req = match req {
            Ok(req) => req,
            Err(err) => {
                self.secrets_page.feedback = Some((err, true));
                cx.notify();
                return;
            }
        };
        let Some(client) = self.secrets_client() else {
            return;
        };
        let (sid, name) = (secret.space_id, secret.name);
        let reload = Some((name.clone(), FormSection::Command));
        self.secret_mutation(
            async move { client.set_mcp_secret_command(&sid, &name, &req).await },
            "Command saved.",
            reload,
            window,
            cx,
        );
    }

    fn test_selected_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let Some(client) = self.secrets_client() else {
            return;
        };
        let (sid, name) = (secret.space_id, secret.name);
        self.secrets_page.busy = true;
        self.secrets_page.test_result = None;
        self.secrets_page.feedback = None;
        let tested = name.clone();
        self.secrets_request(
            async move { client.test_mcp_secret(&sid, &name).await },
            window,
            cx,
            move |app, res, window, cx| {
                app.secrets_page.busy = false;
                match res {
                    Ok(result) => {
                        app.secrets_page.test_result = Some((tested, result));
                        app.refresh_secrets(window, cx);
                    }
                    Err(err) => app.secrets_page.feedback = Some((err, true)),
                }
            },
        );
        cx.notify();
    }

    fn confirm_clear_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let what = if secret.source_kind == "command" {
            "command"
        } else {
            "value"
        };
        let description = format!(
            "This removes the {what} of `{}` and keeps the slot. MCP servers using it stop \
             working until you set it again.",
            secret.name
        );
        let view = cx.entity().clone();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .confirm()
                .title("Clear secret?")
                .description(description.clone())
                .ok_text("Clear")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, window, cx| {
                    view.update(cx, |this, cx| this.clear_selected_secret(window, cx));
                    true
                })
        });
    }

    fn clear_selected_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let Some(client) = self.secrets_client() else {
            return;
        };
        let (sid, name) = (secret.space_id, secret.name);
        let reload = Some((name.clone(), FormSection::Command));
        self.secret_mutation(
            async move { client.clear_mcp_secret(&sid, &name).await },
            "Source cleared.",
            reload,
            window,
            cx,
        );
    }

    fn confirm_delete_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let description = if secret.referenced_by.is_empty() {
            format!("`{}` will be deleted. No MCP server references it.", secret.name)
        } else {
            let servers = secret
                .referenced_by
                .iter()
                .map(|r| format!("• {} ({})", r.server_name, scope_label(&r.scope_id)))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "`{}` will be deleted. These MCP servers reference it and will fail to connect:\n{servers}",
                secret.name
            )
        };
        let view = cx.entity().clone();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .confirm()
                .title("Delete secret?")
                .description(description.clone())
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, window, cx| {
                    view.update(cx, |this, cx| this.delete_selected_secret(window, cx));
                    true
                })
        });
    }

    fn delete_selected_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let Some(client) = self.secrets_client() else {
            return;
        };
        let (sid, name) = (secret.space_id, secret.name);
        self.secrets_page.busy = true;
        self.secrets_request(
            async move { client.delete_mcp_secret(&sid, &name).await },
            window,
            cx,
            move |app, res, window, cx| {
                app.secrets_page.busy = false;
                match res {
                    Ok(_) => {
                        app.secrets_page.selected = None;
                        app.secrets_page.form_for = None;
                        app.secrets_page.history_open = false;
                        app.secrets_page.history = None;
                        app.secrets_page.pending_reload = None;
                        app.clear_secret_value_input(window, cx);
                        app.after_secret_change("Secret deleted.", None, window, cx);
                    }
                    Err(err) => app.secrets_page.feedback = Some((err, true)),
                }
            },
        );
        cx.notify();
    }

    fn load_secret_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(secret) = self.secrets_page.selected_secret().cloned() else {
            return;
        };
        let Some(client) = self.server_client.clone() else {
            return;
        };
        let (sid, name) = (secret.space_id, secret.name);
        let for_name = name.clone();
        self.secrets_page.history_error = None;
        self.secrets_request(
            async move {
                client
                    .list_mcp_secret_audit(Some(&sid), Some(&name), Some(HISTORY_ENTRIES))
                    .await
            },
            window,
            cx,
            move |app, res, _, _| {
                if app.secrets_page.selected.as_deref() != Some(for_name.as_str()) {
                    return;
                }
                match res {
                    Ok(audit) => app.secrets_page.history = Some(audit.entries),
                    Err(err) => {
                        // Shown in the History panel with a Retry button (not "Loading…").
                        app.secrets_page.history = None;
                        app.secrets_page.history_error = Some(err);
                    }
                }
            },
        );
    }

    fn toggle_secret_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secrets_page.history_open = !self.secrets_page.history_open;
        if self.secrets_page.history_open {
            self.secrets_page.history = None;
            self.load_secret_history(window, cx);
        }
        cx.notify();
    }

    fn retry_secret_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.secrets_page.history = None;
        self.load_secret_history(window, cx);
        cx.notify();
    }

    fn add_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(space_id) = self.secrets_page.space_id.clone() else {
            return;
        };
        let name = self.secrets_page.new_name_input.read(cx).value().trim().to_string();
        let description = self
            .secrets_page
            .new_description_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if name.is_empty() {
            self.secrets_page.feedback = Some(("Enter a name for the secret.".to_string(), true));
            cx.notify();
            return;
        }
        // PUT creates *or updates*: "Add" must never silently edit an existing secret.
        if self.secrets_page.secrets.iter().any(|s| s.name == name) {
            let message =
                format!("A secret named `{name}` already exists in this space; it is selected below.");
            if self.secrets_page.selected.as_deref() != Some(name.as_str()) {
                self.select_secret(name, window, cx);
            }
            // After `select_secret`, which clears feedback.
            self.secrets_page.feedback = Some((message, true));
            cx.notify();
            return;
        }
        let Some(client) = self.secrets_client() else {
            return;
        };
        let req = UpsertMcpSecretRequest {
            // Omit an empty description: the server treats "" as "set to empty".
            description: (!description.is_empty()).then_some(description),
            origin: None,
            allow_plain_http: None,
            allow_stdio_env: None,
        };
        let added = name.clone();
        self.secrets_page.busy = true;
        self.secrets_request(
            async move { client.upsert_mcp_secret(&space_id, &name, &req).await },
            window,
            cx,
            move |app, res, window, cx| {
                app.secrets_page.busy = false;
                match res {
                    Ok(_) => {
                        let page = &mut app.secrets_page;
                        page.adding = false;
                        page.selected = Some(added);
                        page.form_for = None;
                        let (n, d) = (page.new_name_input.clone(), page.new_description_input.clone());
                        n.update(cx, |s, cx| s.set_value("", window, cx));
                        d.update(cx, |s, cx| s.set_value("", window, cx));
                        app.after_secret_change("Secret added.", None, window, cx);
                    }
                    Err(err) => app.secrets_page.feedback = Some((err, true)),
                }
            },
        );
        cx.notify();
    }

    fn use_suggested_origin(&mut self, origin: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.secrets_page.origin_input.clone();
        input.update(cx, |s, cx| s.set_value(origin, window, cx));
        cx.notify();
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

impl TiApp {
    /// "Secret `name` <hint>" + "Open Secrets settings" for an MCP server status row.
    pub(super) fn render_mcp_secret_issue(
        &self,
        key: &str,
        issue: McpSecretIssue,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let warn = gpui::Hsla::from(rgb(0xd29922));
        let text = format!("Secret `{}` {}", issue.name, secret_code_hint(&issue.code));
        let (space_id, name) = (issue.space_id, issue.name);
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(div().text_xs().text_color(warn).child(text))
            .child(
                Button::new(SharedString::from(format!("{key}-open-secret")))
                    .outline()
                    .xsmall()
                    .label("Open Secrets settings")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_secrets_settings(
                            Some(space_id.clone()),
                            Some(name.clone()),
                            window,
                            cx,
                        );
                    })),
            )
            .text_color(theme.foreground)
            .into_any_element()
    }

    pub(super) fn render_secrets_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let page = &self.secrets_page;
        let current_space = page
            .space_id
            .clone()
            .unwrap_or_else(|| self.active_space_id.clone());

        let header_actions = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("secrets-refresh-btn")
                    .outline()
                    .small()
                    .icon(IconName::Redo2)
                    .label(if page.loading { "Loading…" } else { "Refresh" })
                    .disabled(page.loading)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.refresh_secrets(window, cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("secrets-add-btn")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .label("Add secret")
                    .disabled(page.adding)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.secrets_page.adding = true;
                        cx.notify();
                    })),
            )
            .into_any_element();

        let mut children: Vec<AnyElement> = vec![settings_page_header(
            SettingsTab::Secrets.label(),
            SettingsTab::Secrets.subtitle(),
            Some(header_actions),
            &theme,
        )];

        if let Some((msg, is_err)) = page.feedback.clone() {
            children.push(settings_feedback_banner(msg, is_err, &theme));
        }
        if let Some(err) = page.load_error.clone() {
            children.push(settings_feedback_banner(
                format!("Failed to load secrets: {err}"),
                true,
                &theme,
            ));
        }

        // Space picker
        let mut spaces: Vec<&SpaceMeta> = self.spaces.iter().collect();
        spaces.sort_by_key(|s| (!s.is_root(), s.name.to_ascii_lowercase()));
        let space_chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child("Space"),
            )
            .children(spaces.into_iter().map(|sp| {
                let selected = sp.id == current_space;
                let sid = sp.id.clone();
                let btn = Button::new(SharedString::from(format!("secrets-space-{}", sp.id)))
                    .xsmall()
                    .label(sp.name.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_secrets_space(sid.clone(), window, cx);
                    }));
                if selected { btn.primary() } else { btn.outline() }
            }))
            .when(!page.value_store.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "New values are stored in {}.",
                            value_store_label(Some(page.value_store.as_str()))
                        )),
                )
            })
            .into_any_element();
        children.push(space_chips);

        if page.adding {
            children.push(self.render_add_secret_form(cx));
        }

        if let Some(name) = page.selected.as_deref() {
            if !page.loading
                && page.load_error.is_none()
                && !page.secrets.is_empty()
                && !page.secrets.iter().any(|s| s.name == name)
            {
                children.push(settings_feedback_banner(
                    format!("No secret named `{name}` in this space."),
                    true,
                    &theme,
                ));
            }
        }

        if page.secrets.is_empty() {
            children.push(
                div()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if page.loading {
                        "Loading secrets…"
                    } else {
                        "No secrets in this space yet. Put {{secret:<name>}} in an MCP server's header or env, or add one here."
                    })
                    .into_any_element(),
            );
        } else {
            for secret in &page.secrets {
                children.push(self.render_secret_card(secret, cx));
            }
        }

        let recent_body = if page.recent.is_empty() {
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No changes recorded.")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(page.recent.iter().map(|e| {
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(audit_line(e, true))
                }))
                .into_any_element()
        };
        children.push(settings_section_card(
            "Recent changes",
            Some("Who changed which secret, and when. Values are never recorded.".into()),
            None,
            recent_body,
            &theme,
        ));

        settings_content_scroll("settings-scroll-secrets", children)
    }

    fn render_add_secret_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let page = &self.secrets_page;
        let body = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Input::new(&page.new_name_input).small())
            .child(Input::new(&page.new_description_input).small())
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("secrets-add-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.secrets_page.adding = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("secrets-add-submit")
                            .primary()
                            .small()
                            .label("Add secret")
                            .disabled(page.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_secret(window, cx);
                            })),
                    ),
            )
            .into_any_element();
        settings_section_card(
            "Add secret",
            Some("Declare a slot; set its value or command afterwards.".into()),
            None,
            body,
            &theme,
        )
    }

    fn render_secret_card(&self, secret: &McpSecret, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let page = &self.secrets_page;
        let open = page.selected.as_deref() == Some(secret.name.as_str());
        let (badge_label, badge_tone) = state_badge(secret);
        let err_color = gpui::Hsla::from(rgb(0xf85149));
        let warn_color = gpui::Hsla::from(rgb(0xd29922));
        let refs = if secret.referenced_by.is_empty() {
            "Not referenced by any MCP server".to_string()
        } else {
            let list = secret
                .referenced_by
                .iter()
                .map(|r| format!("{} ({})", r.server_name, scope_label(&r.scope_id)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Used by {list}")
        };
        let name_click = secret.name.clone();

        let header = div()
            .id(SharedString::from(format!("secret-row-{}", secret.name)))
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap_1()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_secret(name_click.clone(), window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall()
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_family("Menlo")
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(secret.name.clone()),
                    )
                    .child(settings_status_badge(badge_label, badge_tone, &theme))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(source_label(secret)),
                    ),
            )
            .when(!secret.description.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(secret.description.clone()),
                )
            })
            .when_some(state_detail(secret), |el, detail| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(if secret.state == "error" {
                            err_color
                        } else {
                            theme.muted_foreground
                        })
                        .child(detail),
                )
            })
            .child(match secret.origin.clone() {
                Some(origin) => div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("Origin: {origin}")),
                None => div()
                    .text_xs()
                    .text_color(warn_color)
                    .child("Origin: not bound"),
            })
            .child(div().text_xs().text_color(theme.muted_foreground).child(refs));

        div()
            .w_full()
            .p_3()
            .rounded_md()
            .bg(theme.secondary)
            .border_1()
            .border_color(if open { theme.primary } else { theme.border })
            .flex()
            .flex_col()
            .gap_3()
            .child(header)
            .when(open, |el| el.child(self.render_secret_editor(secret, cx)))
            .into_any_element()
    }

    fn render_secret_editor(&self, secret: &McpSecret, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let page = &self.secrets_page;
        let busy = page.busy;
        let err_color = gpui::Hsla::from(rgb(0xf85149));
        let ok_color = gpui::Hsla::from(rgb(0x3fb950));
        let label = |text: &'static str| {
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(text)
        };
        let hint = |text: String| div().text_xs().text_color(theme.muted_foreground).child(text);

        let suggested = if secret.origin.is_none() {
            secret
                .referenced_by
                .iter()
                .find_map(|r| r.url.as_deref().and_then(suggest_origin))
        } else {
            None
        };
        let current_origin = page.origin_input.read(cx).value().trim().to_string();

        let toggle = |id: &'static str, text: &'static str, on: bool, plain: bool| {
            let btn = Button::new(id)
                .xsmall()
                .label(format!("{text}: {}", if on { "On" } else { "Off" }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if plain {
                        this.secrets_page.allow_plain_http = !this.secrets_page.allow_plain_http;
                    } else {
                        this.secrets_page.allow_stdio_env = !this.secrets_page.allow_stdio_env;
                    }
                    cx.notify();
                }));
            if on { btn.primary() } else { btn.outline() }
        };

        // Binding and permissions
        let meta = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(label("Description"))
            .child(Input::new(&page.description_input).small())
            .child(label("Origin"))
            .child(hint(
                "Scheme, host, and port this secret may be sent to (HTTP headers).".to_string(),
            ))
            .child(Input::new(&page.origin_input).small())
            .when_some(
                suggested.filter(|s| *s != current_origin),
                |el, origin| {
                    let apply = origin.clone();
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(hint(format!("Not bound. Suggested from the MCP server: {origin}")))
                            .child(
                                Button::new("secret-use-suggested-origin")
                                    .outline()
                                    .xsmall()
                                    .label("Use suggested origin")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.use_suggested_origin(apply.clone(), window, cx);
                                    })),
                            ),
                    )
                },
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(toggle(
                        "secret-allow-plain-http",
                        "Allow plain HTTP",
                        page.allow_plain_http,
                        true,
                    ))
                    .child(toggle(
                        "secret-allow-stdio-env",
                        "Allow in stdio env",
                        page.allow_stdio_env,
                        false,
                    )),
            )
            .child(
                div().flex().justify_end().child(
                    Button::new("secret-save-meta")
                        .primary()
                        .small()
                        .label("Save settings")
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_secret_meta(window, cx);
                        })),
                ),
            );

        // Source
        let mode = page.mode;
        let mode_btn = |id: &'static str, text: &'static str, m: SecretSourceMode| {
            let btn = Button::new(id)
                .xsmall()
                .label(text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.secrets_page.mode = m;
                    cx.notify();
                }));
            if mode == m { btn.primary() } else { btn.outline() }
        };
        let source_body = match mode {
            SecretSourceMode::Value => {
                let replacing = secret.source_kind == "value";
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(replacing, |el| {
                        el.child(hint(format!(
                            "•••• set {} · stored in {}",
                            format_ts(
                                secret.source_set_at.as_deref().unwrap_or(&secret.updated_at)
                            ),
                            value_store_label(secret.value_store.as_deref())
                        )))
                    })
                    .child(hint(
                        "At least 8 characters. It can't be read back after saving.".to_string(),
                    ))
                    .child(Input::new(&page.value_input).small())
                    .child(
                        div().flex().justify_end().child(
                            Button::new("secret-save-value")
                                .primary()
                                .small()
                                .label(if replacing { "Replace value" } else { "Save value" })
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_secret_value(window, cx);
                                })),
                        ),
                    )
                    .into_any_element()
            }
            SecretSourceMode::Command => {
                let candidates = page
                    .secrets
                    .iter()
                    .filter(|s| {
                        s.source_kind == "value" && s.allow_stdio_env && s.name != secret.name
                    })
                    .map(|s| s.name.clone())
                    .collect::<Vec<_>>();
                let env_hint = if candidates.is_empty() {
                    "Env values reference value secrets in this space with “Allow in stdio env” on; none yet.".to_string()
                } else {
                    format!("Available: {}", candidates.join(", "))
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Command"))
                    .child(hint(
                        "One argument per line; runs without a shell. Its stdout is the value."
                            .to_string(),
                    ))
                    .child(Textarea::new(&page.argv_input).small())
                    .child(label("Environment"))
                    .child(hint(env_hint))
                    .child(Textarea::new(&page.env_input).small())
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(label("Timeout (seconds)"))
                                    .child(hint("Default 10, max 60".to_string()))
                                    .child(Input::new(&page.timeout_input).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(label("Cache TTL (seconds)"))
                                    .child(hint("Default 300; 0 runs it on every connect".to_string()))
                                    .child(Input::new(&page.ttl_input).small()),
                            ),
                    )
                    .child(
                        div().flex().justify_end().child(
                            Button::new("secret-save-command")
                                .primary()
                                .small()
                                .label("Save command")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_secret_command(window, cx);
                                })),
                        ),
                    )
                    .into_any_element()
            }
        };
        let source = div()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(label("Source"))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(mode_btn("secret-mode-value", "Value", SecretSourceMode::Value))
                            .child(mode_btn(
                                "secret-mode-command",
                                "Command",
                                SecretSourceMode::Command,
                            )),
                    ),
            )
            .child(source_body);

        // Actions
        let test_result = page
            .test_result
            .as_ref()
            .filter(|(name, _)| *name == secret.name)
            .map(|(_, res)| {
                if res.ok {
                    div().text_xs().text_color(ok_color).child("OK")
                } else {
                    let code = res.error_code.clone().unwrap_or_else(|| "error".to_string());
                    let hint = secret_code_hint(&code);
                    div()
                        .text_xs()
                        .text_color(err_color)
                        .child(format!("{code}: {hint}"))
                }
            });
        let no_source = secret.source_kind == "none";
        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Button::new("secret-test")
                    .outline()
                    .small()
                    .label("Test")
                    .disabled(busy || no_source)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.test_selected_secret(window, cx);
                    })),
            )
            .when_some(test_result, |el, r| el.child(r))
            .child(div().flex_1())
            .child(
                Button::new("secret-history")
                    .ghost()
                    .small()
                    .label(if page.history_open { "Hide history" } else { "History" })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_secret_history(window, cx);
                    })),
            )
            .child(
                Button::new("secret-clear")
                    .outline()
                    .small()
                    .label("Clear")
                    .disabled(busy || no_source)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.confirm_clear_secret(window, cx);
                    })),
            )
            .child(
                Button::new("secret-delete")
                    .danger()
                    .small()
                    .label("Delete")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.confirm_delete_secret(window, cx);
                    })),
            );

        let history = page.history_open.then(|| {
            let body = match &page.history {
                None if page.history_error.is_some() => div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div().text_xs().text_color(err_color).child(format!(
                            "Failed to load history: {}",
                            page.history_error.clone().unwrap_or_default()
                        )),
                    )
                    .child(
                        Button::new("secret-history-retry")
                            .outline()
                            .xsmall()
                            .label("Retry")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.retry_secret_history(window, cx);
                            })),
                    )
                    .into_any_element(),
                None => div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Loading…")
                    .into_any_element(),
                Some(entries) if entries.is_empty() => div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No changes recorded.")
                    .into_any_element(),
                Some(entries) => div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(entries.iter().map(|e| {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(audit_line(e, false))
                    }))
                    .into_any_element(),
            };
            div()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap_1()
                .child(label("History"))
                .child(body)
        });

        div()
            .pt_3()
            .border_t_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap_3()
            .child(meta)
            .child(source)
            .child(actions)
            .when_some(history, |el, h| el.child(h))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_secrets_deep_link() {
        assert_eq!(
            parse_secrets_settings_uri("TI://Settings/Secrets?name=a.b"),
            Some((None, Some("a.b".to_string())))
        );
        assert_eq!(parse_secrets_settings_uri("horsie://settings/secretsx"), None);
        assert_eq!(
            parse_secrets_settings_uri("horsie://settings/secrets?space=sp-1&name=github.token"),
            Some((Some("sp-1".to_string()), Some("github.token".to_string())))
        );
        assert_eq!(
            parse_secrets_settings_uri("horsie://settings/secrets"),
            Some((None, None))
        );
        assert_eq!(
            parse_secrets_settings_uri("horsie://settings/secrets/?name=a%2Eb"),
            Some((None, Some("a.b".to_string())))
        );
        assert_eq!(parse_secrets_settings_uri("horsie://settings/general"), None);
        assert_eq!(parse_secrets_settings_uri("horsie://session/s1"), None);
    }

    #[test]
    fn suggests_canonical_origin() {
        assert_eq!(
            suggest_origin("https://api.github.com/mcp").as_deref(),
            Some("https://api.github.com:443")
        );
        // Same result as the server's binding parser.
        let url = "http://LOCALHOST:8080/x?y";
        assert_eq!(
            suggest_origin(url),
            horsie_extensions::parse_secret_origin(url).ok().map(|o| o.canonical())
        );
        assert_eq!(suggest_origin("ftp://example.com"), None);
        assert_eq!(suggest_origin("https://user@example.com/"), None);
    }

    #[test]
    fn env_lines_become_secret_refs() {
        let env = parse_env_lines("OP_TOKEN=bootstrap.token\n\nB = {{secret:b.key}}\n").unwrap();
        assert_eq!(env.get("OP_TOKEN").map(String::as_str), Some("{{secret:bootstrap.token}}"));
        assert_eq!(env.get("B").map(String::as_str), Some("{{secret:b.key}}"));
        assert!(parse_env_lines("OP_TOKEN=").is_err());
        assert!(parse_env_lines("NOEQUALS").is_err());
    }

    #[test]
    fn hints_for_codes() {
        assert_eq!(secret_code_hint("command_timeout"), "command timed out");
        assert_eq!(secret_code_hint("command_exit_2"), "command exited with status 2");
        assert_eq!(secret_code_hint("weird_code"), "weird_code");
    }

    #[test]
    fn parse_secs_enforces_cache_ttl_max() {
        assert_eq!(parse_secs("0", "Cache TTL", 0, Some(86_400)), Ok(Some(0)));
        assert_eq!(parse_secs("86400", "Cache TTL", 0, Some(86_400)), Ok(Some(86_400)));
        let err = parse_secs("86401", "Cache TTL", 0, Some(86_400)).unwrap_err();
        assert!(err.contains("86400"), "{err}");
    }
}
