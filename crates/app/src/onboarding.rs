use crate::app::TiApp;
use crate::bot_avatar::render_bot_avatar;
use crate::server_bridge::to_api_external_agents_config;
use crate::settings::AppSettings;
use crate::settings_ui::{StatusBadgeTone, settings_divider, settings_status_badge};
use futures::StreamExt;
use futures::channel::mpsc as futures_mpsc;
use gpui::{
    AnyElement, Context, FontWeight, Hsla, SharedString, Window, div, prelude::*, px, rgb,
};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, Theme};
use horsie_api::settings::{
    ProviderConfig, StartClaudeCodeSignInResponse, UpdateProviderConfigRequest,
    UpdateSettingsRequest,
};
use horsie_core::{AgentTarget, ExternalAgentsConfig, RuntimeProbeInfo};

pub const DEMO_PROVIDER_ID: &str = "demo";
pub const DEMO_MODEL_ID: &str = "ti-demo-v1";

pub const CC_DEFAULT_MODEL: &str = "claude-opus-4-6";
pub const CC_QUICK_MODELS: &[&str] = &["claude-opus-4-6", "sonnet"];

pub const AGY_DEFAULT_MODEL: &str = "gemini-helium-medium";
pub const AGY_QUICK_MODELS: &[&str] = &["gemini-helium-medium", "gemini-4-neon-medium"];

/// Max model pills shown for Pi (besides "Default"); the full catalog lives in Settings.
pub const PI_MAX_QUICK_MODELS: usize = 3;

pub const ANTHROPIC_DEFAULT_MODEL: &str = "claude-sonnet-4-20250514";
pub const OPENAI_DEFAULT_BASE_URL: &str = "http://localhost:11434/v1";
pub const OPENAI_DEFAULT_MODEL: &str = "gpt-4o-mini";
pub const VERTEX_DEFAULT_MODEL: &str = "gemini-2.5-pro";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnboardingStep {
    #[default]
    Welcome,
    ChooseRuntime,
    Ready,
}

impl OnboardingStep {
    pub const ALL: [Self; 3] = [Self::Welcome, Self::ChooseRuntime, Self::Ready];

    pub fn index(self) -> usize {
        match self {
            Self::Welcome => 0,
            Self::ChooseRuntime => 1,
            Self::Ready => 2,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::ChooseRuntime => "Runtime & Model",
            Self::Ready => "Ready",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Welcome => Self::ChooseRuntime,
            Self::ChooseRuntime | Self::Ready => Self::Ready,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Welcome | Self::ChooseRuntime => Self::Welcome,
            Self::Ready => Self::ChooseRuntime,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ByokProvider {
    #[default]
    Anthropic,
    OpenAi,
    Vertex,
}

impl ByokProvider {
    pub fn id(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Vertex => "vertex",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI / Local",
            Self::Vertex => "Vertex",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => ANTHROPIC_DEFAULT_MODEL,
            Self::OpenAi => OPENAI_DEFAULT_MODEL,
            Self::Vertex => VERTEX_DEFAULT_MODEL,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnboardingRuntimeChoice {
    ClaudeCode { model: String },
    Agy { model: String },
    /// Pi Agent; an empty `model` keeps Pi's configured/discovered default.
    Pi { model: String },
    NativeByok { provider: ByokProvider, model: String },
    Demo,
}

impl OnboardingRuntimeChoice {
    pub fn to_agent_target(&self) -> AgentTarget {
        match self {
            Self::ClaudeCode { model } => AgentTarget::claude_code(non_empty(model)),
            Self::Agy { model } => AgentTarget::agy(non_empty(model)),
            Self::Pi { model } => AgentTarget::pi(non_empty(model)),
            Self::NativeByok { provider, model } => {
                let m = non_empty(model).unwrap_or_else(|| provider.default_model().to_string());
                AgentTarget::native(provider.id(), m)
            }
            Self::Demo => AgentTarget::native(DEMO_PROVIDER_ID, DEMO_MODEL_ID),
        }
    }

    pub fn summary_title(&self) -> &'static str {
        match self {
            Self::ClaudeCode { .. } => "Claude Code",
            Self::Agy { .. } => "Antigravity (agy)",
            Self::Pi { .. } => "Pi Agent",
            Self::NativeByok { provider, .. } => provider.label(),
            Self::Demo => "Offline Demo Mode",
        }
    }

    pub fn summary_model(&self) -> String {
        match self {
            Self::ClaudeCode { model } | Self::Agy { model } | Self::Pi { model } => {
                if model.trim().is_empty() {
                    "Default".to_string()
                } else {
                    model.trim().to_string()
                }
            }
            Self::NativeByok { provider, model } => non_empty(model)
                .unwrap_or_else(|| provider.default_model().to_string()),
            Self::Demo => format!("{DEMO_PROVIDER_ID} / {DEMO_MODEL_ID}"),
        }
    }

    /// Enables the external runtime this choice runs on, so the server doesn't skip it as the
    /// default target. Returns `true` if the config changed and needs saving.
    pub fn enable_runtime(&self, ext: &mut ExternalAgentsConfig) -> bool {
        let cfg = match self {
            Self::ClaudeCode { .. } => &mut ext.claude_code,
            Self::Agy { .. } => &mut ext.agy,
            Self::Pi { .. } => &mut ext.pi,
            Self::NativeByok { .. } | Self::Demo => return false,
        };
        let changed = !cfg.enabled;
        cfg.enabled = true;
        changed
    }
}

/// Pi CLI detection state shown in the wizard, derived from the server's runtime probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiDetection {
    Probing,
    NotChecked,
    Found {
        path: Option<String>,
        version: Option<String>,
        /// Non-fatal probe issue, e.g. `pi --list-models` failed.
        warning: Option<String>,
    },
    NotFound,
    /// The binary resolved, but `pi --version` failed.
    ProbeError {
        message: String,
    },
}

pub const PI_INSTALL_HINT: &str = "Pi CLI ('pi') not found in PATH or common install locations. \
     Install Pi (or set its path in Settings → Models → External Agents), then Re-check.";

impl PiDetection {
    pub fn from_probe(probe: Option<&RuntimeProbeInfo>, probing: bool) -> Self {
        match probe {
            None if probing => Self::Probing,
            None => Self::NotChecked,
            Some(p) if p.available => Self::Found {
                path: p.resolved_binary_path.clone(),
                version: p.version.clone().filter(|v| !v.trim().is_empty()),
                warning: p.error.clone().filter(|e| !e.trim().is_empty()),
            },
            Some(p) if p.resolved_binary_path.is_some() => Self::ProbeError {
                message: p
                    .error
                    .clone()
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or_else(|| "`pi --version` failed.".to_string()),
            },
            Some(_) => Self::NotFound,
        }
    }

    pub fn is_found(&self) -> bool {
        matches!(self, Self::Found { .. })
    }

    pub fn badge(&self) -> (String, StatusBadgeTone) {
        match self {
            Self::Probing => ("Detecting…".to_string(), StatusBadgeTone::Muted),
            Self::NotChecked => ("Not checked".to_string(), StatusBadgeTone::Muted),
            Self::Found { version, .. } => {
                let label = match version {
                    Some(v) => format!("Installed · v{v}"),
                    None => "Installed".to_string(),
                };
                (label, StatusBadgeTone::Success)
            }
            Self::NotFound => ("Not installed".to_string(), StatusBadgeTone::Muted),
            Self::ProbeError { .. } => ("Error".to_string(), StatusBadgeTone::Error),
        }
    }

    /// One-line diagnostic under the Pi card header.
    pub fn detail(&self) -> String {
        match self {
            Self::Probing => "Detecting the Pi CLI and its models…".to_string(),
            Self::NotChecked => "Not checked yet. Click Re-check to detect the Pi CLI.".to_string(),
            Self::Found { path, warning, .. } => {
                let mut text = match path {
                    Some(path) => format!("Found 'pi' at {path}"),
                    None => "Found 'pi' on PATH".to_string(),
                };
                if let Some(w) = warning {
                    text.push_str(&format!(" · Model list unavailable: {w}"));
                }
                text
            }
            Self::NotFound => PI_INSTALL_HINT.to_string(),
            Self::ProbeError { message } => message.clone(),
        }
    }
}

/// Quick-pick Pi models (shown next to the "Default" pill): discovered models, deduplicated and
/// capped at [`PI_MAX_QUICK_MODELS`]. A currently selected model outside that list is kept.
pub fn pi_quick_models(probe: Option<&RuntimeProbeInfo>, selected: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(p) = probe {
        for m in &p.discovered_models {
            let m = m.trim();
            if out.len() >= PI_MAX_QUICK_MODELS {
                break;
            }
            if !m.is_empty() && !out.iter().any(|o| o == m) {
                out.push(m.to_string());
            }
        }
    }
    let selected = selected.trim();
    if !selected.is_empty() && !out.iter().any(|o| o == selected) {
        out.push(selected.to_string());
    }
    out
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Returns `true` when any non-demo native provider is already configured.
pub fn has_real_native_provider(configs: &[ProviderConfig]) -> bool {
    configs.iter().any(|cfg| {
        if cfg.id == DEMO_PROVIDER_ID {
            return false;
        }
        if cfg.api_key_set {
            return true;
        }
        if cfg.id == "vertex" {
            let has_project = cfg
                .project_id
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty());
            if has_project || cfg.active {
                return true;
            }
        }
        cfg.active
    })
}

/// Pure trigger rule: auto-open ONLY on a fresh, unconfigured install.
pub fn should_auto_open_wizard(
    onboarding_completed: bool,
    has_real_provider: bool,
    has_signed_in_cli: bool,
) -> bool {
    !onboarding_completed && !has_real_provider && !has_signed_in_cli
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupOnboardingDecision {
    OpenWizard,
    MarkCompletedSilently,
    DoNothing,
}

/// Returns `true` when `default_target` points to any non-demo provider or external runtime.
pub fn has_non_demo_default_target(target: Option<&AgentTarget>) -> bool {
    match target {
        None => false,
        Some(AgentTarget::Native { provider_id, .. }) => provider_id != DEMO_PROVIDER_ID,
        Some(AgentTarget::ClaudeCode { .. } | AgentTarget::Agy { .. } | AgentTarget::Pi { .. }) => {
            true
        }
    }
}

/// Pure startup decision rule that never falsely opens the wizard on transient probe errors
/// or for existing users with a configured provider, default target, or external CLI.
pub fn decide_startup_onboarding(
    onboarding_completed: bool,
    has_real_provider: bool,
    has_non_demo_default: bool,
    cc_signed_in: Option<bool>,
    agy_signed_in: Option<bool>,
    pi_available: bool,
) -> StartupOnboardingDecision {
    if onboarding_completed {
        return StartupOnboardingDecision::DoNothing;
    }
    if has_real_provider || has_non_demo_default {
        return StartupOnboardingDecision::MarkCompletedSilently;
    }
    if cc_signed_in == Some(true) || agy_signed_in == Some(true) || pi_available {
        return StartupOnboardingDecision::MarkCompletedSilently;
    }
    let (Some(cc), Some(agy)) = (cc_signed_in, agy_signed_in) else {
        // Transient error checking CLI auth — bail out without interrupting the user.
        return StartupOnboardingDecision::DoNothing;
    };
    if should_auto_open_wizard(
        onboarding_completed,
        has_real_provider,
        cc || agy || pi_available,
    ) {
        StartupOnboardingDecision::OpenWizard
    } else {
        StartupOnboardingDecision::MarkCompletedSilently
    }
}

pub struct OnboardingState {
    pub open: bool,
    pub step: OnboardingStep,
    pub selected_runtime: Option<OnboardingRuntimeChoice>,
    pub cc_model: String,
    pub agy_model: String,
    /// Empty = Pi's configured/discovered default.
    pub pi_model: String,
    pub byok_provider: ByokProvider,
    pub cc_auth_token_configured: Option<bool>,
    pub cc_auth_busy: bool,
    pub cc_auth_error: Option<String>,
    pub cc_sign_in_attempt: Option<StartClaudeCodeSignInResponse>,
    pub byok_saved_ok: bool,
    pub verifying: bool,
    pub feedback: Option<(String, bool)>,
    pub startup_check_in_flight: bool,
}

impl Default for OnboardingState {
    fn default() -> Self {
        Self {
            open: false,
            step: OnboardingStep::Welcome,
            selected_runtime: None,
            cc_model: CC_DEFAULT_MODEL.to_string(),
            agy_model: AGY_DEFAULT_MODEL.to_string(),
            pi_model: String::new(),
            byok_provider: ByokProvider::Anthropic,
            cc_auth_token_configured: None,
            cc_auth_busy: false,
            cc_auth_error: None,
            cc_sign_in_attempt: None,
            byok_saved_ok: false,
            verifying: false,
            feedback: None,
            startup_check_in_flight: false,
        }
    }
}

impl OnboardingState {
    pub fn open_fresh(&mut self) {
        self.open = true;
        self.step = OnboardingStep::Welcome;
        self.feedback = None;
        self.cc_auth_error = None;
    }

    pub fn advance(&mut self) {
        self.step = self.step.next();
        if self.step == OnboardingStep::Ready {
            self.feedback = None;
        }
    }

    pub fn go_back(&mut self) {
        self.step = self.step.prev();
    }

    pub fn select_demo(&mut self) {
        self.selected_runtime = Some(OnboardingRuntimeChoice::Demo);
        self.feedback = None;
        self.step = OnboardingStep::Ready;
    }

    /// Selects Pi Agent; `model = None` keeps the current `pi_model` choice.
    pub fn select_pi(&mut self, model: Option<String>) {
        if let Some(model) = model {
            self.pi_model = model.trim().to_string();
        }
        self.selected_runtime = Some(OnboardingRuntimeChoice::Pi {
            model: self.pi_model.clone(),
        });
        self.feedback = None;
    }

    pub fn selected_agent_target(&self) -> AgentTarget {
        self.selected_runtime
            .as_ref()
            .unwrap_or(&OnboardingRuntimeChoice::Demo)
            .to_agent_target()
    }

    pub fn can_continue_from_runtime(&self) -> bool {
        self.selected_runtime.is_some()
    }
}

impl TiApp {
    /// Runs once during startup. Existing configured users (real native provider, non-demo
    /// `default_target`, or signed-in/available external CLI) are silently marked
    /// `onboarding_completed = true` and never interrupted. Transient auth probe errors bail out.
    pub(crate) fn maybe_trigger_onboarding_on_startup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local = AppSettings::load(&self.data_dir);
        if local.onboarding_completed {
            return;
        }
        if has_real_native_provider(&self.provider_configs)
            || has_non_demo_default_target(self.default_target.as_ref())
        {
            self.mark_onboarding_completed_silently();
            return;
        }
        let Some(client) = self.server_client.clone() else {
            return;
        };
        if self.onboarding.startup_check_in_flight {
            return;
        }
        self.onboarding.startup_check_in_flight = true;

        let (tx, mut rx) = futures_mpsc::unbounded::<(Option<bool>, Option<bool>, bool)>();
        self.runtime.spawn(async move {
            let (cc, agy, probes) = tokio::join!(
                client.get_claude_code_auth(),
                client.get_agy_auth(),
                client.probe_external_agents(),
            );
            let cc_signed_in = cc.ok().map(|s| s.token_configured);
            let agy_signed_in = agy.ok().map(|s| s.signed_in);
            let pi_available = probes
                .ok()
                .map(|list| {
                    list.iter()
                        .any(|p| p.runtime_id == horsie_core::RUNTIME_PI && p.available)
                })
                .unwrap_or(false);
            let _ = tx.unbounded_send((cc_signed_in, agy_signed_in, pi_available));
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some((cc_signed_in, agy_signed_in, pi_available)) = rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    app.onboarding.startup_check_in_flight = false;
                    app.onboarding.cc_auth_token_configured = cc_signed_in;
                    if let Some(signed_in) = agy_signed_in {
                        app.agy_auth_signed_in = Some(signed_in);
                    }
                    let has_provider = has_real_native_provider(&app.provider_configs);
                    let has_default = has_non_demo_default_target(app.default_target.as_ref());
                    let completed = AppSettings::load(&app.data_dir).onboarding_completed;
                    match decide_startup_onboarding(
                        completed,
                        has_provider,
                        has_default,
                        cc_signed_in,
                        agy_signed_in,
                        pi_available,
                    ) {
                        StartupOnboardingDecision::OpenWizard => {
                            app.onboarding.open_fresh();
                            app.probe_external_agents(window, cx);
                        }
                        StartupOnboardingDecision::MarkCompletedSilently => {
                            app.mark_onboarding_completed_silently();
                        }
                        StartupOnboardingDecision::DoNothing => {}
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn close_setup_wizard(&mut self, cx: &mut Context<Self>) {
        self.onboarding.open = false;
        self.onboarding.feedback = None;
        self.onboarding.cc_auth_error = None;
        self.onboarding.verifying = false;
        self.agy_auth_error = None;
        cx.notify();
    }

    pub(crate) fn open_setup_wizard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.onboarding.open_fresh();
        if self.onboarding.selected_runtime.is_none() {
            if self.onboarding.cc_auth_token_configured == Some(true) {
                self.onboarding.selected_runtime = Some(OnboardingRuntimeChoice::ClaudeCode {
                    model: self.onboarding.cc_model.clone(),
                });
            } else if self.agy_auth_signed_in == Some(true) {
                self.onboarding.selected_runtime = Some(OnboardingRuntimeChoice::Agy {
                    model: self.onboarding.agy_model.clone(),
                });
            } else if self
                .external_agent_probes
                .get(horsie_core::RUNTIME_PI)
                .is_some_and(|p| p.available)
            {
                self.onboarding.select_pi(None);
            }
        }
        self.refresh_onboarding_claude_code_auth(window, cx);
        self.refresh_agy_auth(window, cx);
        self.probe_external_agents(window, cx);
        cx.notify();
    }

    fn mark_onboarding_completed_silently(&self) {
        let mut settings = AppSettings::load(&self.data_dir);
        if !settings.onboarding_completed {
            settings.onboarding_completed = true;
            let _ = settings.save(&self.data_dir);
        }
    }

    fn finish_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enable_onboarding_runtime(window, cx) {
            return;
        }
        let target = self.onboarding.selected_agent_target();
        self.set_global_default_target(Some(target), window, cx);
        self.mark_onboarding_completed_silently();
        self.onboarding.open = false;
        self.onboarding.feedback = None;
        let ti_space_id = self.ti_bot.space_id.clone();
        self.open_ti_space_chat(ti_space_id, window, cx);
        cx.notify();
    }

    /// Enables the selected external runtime (e.g. `external_agents.pi.enabled`) on the server.
    /// Returns `false` (and shows the error) if saving failed, so the wizard stays open.
    fn enable_onboarding_runtime(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(choice) = self.onboarding.selected_runtime.clone() else {
            return true;
        };
        let mut ext = self.external_agents.clone();
        if !choice.enable_runtime(&mut ext) {
            return true;
        }
        let Some(client) = self.server_client.clone() else {
            self.onboarding.feedback = Some(("Not connected to server.".to_string(), true));
            cx.notify();
            return false;
        };
        let req = UpdateSettingsRequest::new(
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(to_api_external_agents_config(&ext)),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        match self.runtime.block_on(client.update_settings(&req)) {
            Ok(_) => {
                self.external_agents = ext;
                self.sync_external_model_selects(window, cx);
                true
            }
            Err(err) => {
                self.onboarding.feedback = Some((
                    format!("Failed to enable {}: {err}", choice.summary_title()),
                    true,
                ));
                cx.notify();
                false
            }
        }
    }

    fn refresh_onboarding_claude_code_auth(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.server_client.clone() else {
            return;
        };
        let (tx, mut rx) = futures_mpsc::unbounded::<Option<bool>>();
        self.runtime.spawn(async move {
            let status = client
                .get_claude_code_auth()
                .await
                .ok()
                .map(|s| s.token_configured);
            let _ = tx.unbounded_send(status);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(configured) = rx.next().await {
                let _ = this.update_in(cx, |app, _, cx| {
                    app.onboarding.cc_auth_token_configured = configured;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_onboarding_claude_code_sign_in(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding.cc_auth_busy {
            return;
        }
        let Some(client) = self.server_client.clone() else {
            return;
        };
        self.onboarding.cc_auth_busy = true;
        self.onboarding.cc_auth_error = None;
        cx.notify();

        let (tx, mut rx) =
            futures_mpsc::unbounded::<Result<StartClaudeCodeSignInResponse, String>>();
        self.runtime.spawn(async move {
            let res = client
                .start_claude_code_sign_in()
                .await
                .map_err(|e| e.to_string());
            let _ = tx.unbounded_send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    app.onboarding.cc_auth_busy = false;
                    match res {
                        Ok(started) => {
                            let url = started.url.clone();
                            app.onboarding.cc_sign_in_attempt = Some(started);
                            app.onboarding_cc_code_input.update(cx, |inp, cx| {
                                inp.set_value(String::new(), window, cx);
                            });
                            cx.open_url(&url);
                        }
                        Err(err) => {
                            app.onboarding.cc_auth_error = Some(err);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn submit_onboarding_claude_code_code(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding.cc_auth_busy {
            return;
        }
        let Some(attempt) = self.onboarding.cc_sign_in_attempt.clone() else {
            return;
        };
        let code = self
            .onboarding_cc_code_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if code.is_empty() {
            self.onboarding.cc_auth_error =
                Some("Paste the authorization code shown by Claude Code first.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.server_client.clone() else {
            return;
        };
        self.onboarding.cc_auth_busy = true;
        self.onboarding.cc_auth_error = None;
        cx.notify();

        let (tx, mut rx) = futures_mpsc::unbounded::<Result<bool, String>>();
        self.runtime.spawn(async move {
            let res = client
                .submit_claude_code_sign_in_code(&attempt.sign_in_id, code)
                .await
                .map(|s| s.token_configured)
                .map_err(|e| e.to_string());
            let _ = tx.unbounded_send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(res) = rx.next().await {
                let _ = this.update_in(cx, |app, window, cx| {
                    app.onboarding.cc_auth_busy = false;
                    match res {
                        Ok(configured) => {
                            app.onboarding.cc_auth_token_configured = Some(configured);
                            app.onboarding.cc_sign_in_attempt = None;
                            app.onboarding_cc_code_input.update(cx, |inp, cx| {
                                inp.set_value(String::new(), window, cx);
                            });
                            if configured {
                                app.onboarding.selected_runtime =
                                    Some(OnboardingRuntimeChoice::ClaudeCode {
                                        model: app.onboarding.cc_model.clone(),
                                    });
                            }
                            app.probe_external_agents(window, cx);
                        }
                        Err(err) => {
                            app.onboarding.cc_auth_error = Some(err);
                            app.onboarding.cc_sign_in_attempt = None;
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn cancel_onboarding_claude_code_sign_in(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(attempt) = self.onboarding.cc_sign_in_attempt.take() else {
            return;
        };
        self.onboarding.cc_auth_error = None;
        self.onboarding_cc_code_input.update(cx, |inp, cx| {
            inp.set_value(String::new(), window, cx);
        });
        if let Some(client) = self.server_client.clone() {
            self.runtime.spawn(async move {
                let _ = client.cancel_claude_code_sign_in(&attempt.sign_in_id).await;
            });
        }
        cx.notify();
    }

    fn save_and_verify_onboarding_byok(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.onboarding.verifying {
            return;
        }
        let Some(client) = self.server_client.clone() else {
            self.onboarding.feedback = Some(("Not connected to server.".to_string(), true));
            cx.notify();
            return;
        };
        let provider = self.onboarding.byok_provider;
        let provider_id = provider.id().to_string();
        let api_key = self
            .onboarding_api_key_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let base_url = self
            .onboarding_base_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let project_id = self
            .onboarding_project_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let model_raw = self
            .onboarding_model_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let model = if model_raw.is_empty() {
            provider.default_model().to_string()
        } else {
            model_raw
        };

        let req = match provider {
            ByokProvider::Anthropic => {
                if api_key.is_empty() {
                    self.onboarding.feedback =
                        Some(("Please enter an Anthropic API key.".to_string(), true));
                    cx.notify();
                    return;
                }
                UpdateProviderConfigRequest::new(
                    None,
                    None,
                    Some(api_key),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            }
            ByokProvider::OpenAi => {
                let effective_url = if base_url.is_empty() {
                    OPENAI_DEFAULT_BASE_URL.to_string()
                } else {
                    base_url
                };
                let key_opt = (!api_key.is_empty()).then_some(api_key);
                UpdateProviderConfigRequest::new(
                    None,
                    Some(effective_url),
                    key_opt,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            }
            ByokProvider::Vertex => {
                if project_id.is_empty() {
                    self.onboarding.feedback =
                        Some(("Please enter a GCP project ID.".to_string(), true));
                    cx.notify();
                    return;
                }
                UpdateProviderConfigRequest::new(
                    None,
                    None,
                    None,
                    Some(project_id),
                    Some("global".to_string()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            }
        };

        self.onboarding.verifying = true;
        self.onboarding.feedback = Some(("Saving and verifying provider…".to_string(), false));
        cx.notify();

        let (tx, mut rx) =
            futures_mpsc::unbounded::<(Result<ProviderConfig, String>, Option<(String, bool)>)>();
        self.runtime.spawn(async move {
            let save_res = client
                .update_provider_config(&provider_id, &req)
                .await
                .map_err(|e| e.to_string());
            let verify_res = if save_res.is_ok() {
                match client.test_provider_auth(&provider_id).await {
                    Ok(res) => Some((res.message, !res.ok)),
                    Err(err) => Some((format!("Saved, but check returned: {err}"), false)),
                }
            } else {
                None
            };
            let _ = tx.unbounded_send((save_res, verify_res));
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Some((save_res, verify_res)) = rx.next().await {
                let _ = this.update_in(cx, |app, _, cx| {
                    app.onboarding.verifying = false;
                    match save_res {
                        Ok(cfg) => {
                            if let Some(slot) =
                                app.provider_configs.iter_mut().find(|c| c.id == cfg.id)
                            {
                                *slot = cfg;
                            } else {
                                app.provider_configs.push(cfg);
                            }
                            app.onboarding.byok_saved_ok = true;
                            app.onboarding.selected_runtime =
                                Some(OnboardingRuntimeChoice::NativeByok {
                                    provider,
                                    model: model.clone(),
                                });
                            app.onboarding.feedback = verify_res.or_else(|| {
                                Some((format!("{} saved and selected.", provider.label()), false))
                            });
                        }
                        Err(err) => {
                            app.onboarding.byok_saved_ok = false;
                            app.onboarding.feedback =
                                Some((format!("Failed to save provider: {err}"), true));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn render_onboarding_overlay(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let step = self.onboarding.step;

        div()
            .id("onboarding-wizard-backdrop")
            .absolute()
            .inset_0()
            .bg(gpui::black().opacity(0.68))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("onboarding-wizard-dialog")
                    .w(px(680.0))
                    .max_w_full()
                    .max_h_full()
                    .rounded_xl()
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(self.render_onboarding_header(step, &theme, cx))
                    .child(
                        div()
                            .id("onboarding-wizard-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_6()
                            .py_5()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(match step {
                                OnboardingStep::Welcome => {
                                    self.render_onboarding_welcome_step(&theme, cx)
                                }
                                OnboardingStep::ChooseRuntime => {
                                    self.render_onboarding_runtime_step(&theme, cx)
                                }
                                OnboardingStep::Ready => {
                                    self.render_onboarding_ready_step(&theme, cx)
                                }
                            }),
                    )
                    .child(self.render_onboarding_footer(step, &theme, cx)),
            )
            .into_any_element()
    }

    fn render_onboarding_header(
        &self,
        active_step: OnboardingStep,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let step_items: Vec<AnyElement> = OnboardingStep::ALL
            .into_iter()
            .enumerate()
            .map(|(idx, s)| {
                let is_active = s == active_step;
                let is_done = idx < active_step.index();
                let dot_bg = if is_active || is_done {
                    theme.primary
                } else {
                    theme.secondary
                };
                let dot_fg = if is_active || is_done {
                    theme.primary_foreground
                } else {
                    theme.muted_foreground
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(20.0))
                            .h(px(20.0))
                            .rounded_full()
                            .bg(dot_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(dot_fg)
                            .child(if is_done {
                                Icon::new(IconName::Check)
                                    .size(px(12.0))
                                    .text_color(dot_fg)
                                    .into_any_element()
                            } else {
                                format!("{}", idx + 1).into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(if is_active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if is_active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(s.title()),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .w_full()
            .px_6()
            .py_4()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(div().flex().items_center().gap_4().children(step_items))
            .child(
                Button::new("onboarding-close-btn")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Close setup wizard")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_setup_wizard(cx);
                    })),
            )
            .into_any_element()
    }

    fn render_onboarding_welcome_step(
        &self,
        theme: &Theme,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let cc_probe = self.external_agent_probes.get(horsie_core::RUNTIME_CLAUDE_CODE);
        let agy_probe = self.external_agent_probes.get(horsie_core::RUNTIME_AGY);

        let (cc_label, cc_tone) = match (
            cc_probe.is_some_and(|p| p.available),
            self.onboarding.cc_auth_token_configured,
        ) {
            (_, Some(true)) => ("Signed in", StatusBadgeTone::Success),
            (true, _) => ("Installed · Sign in optional", StatusBadgeTone::Warning),
            (false, _) => ("Not detected", StatusBadgeTone::Muted),
        };

        let (agy_label, agy_tone) = match (
            agy_probe.is_some_and(|p| p.available),
            self.agy_auth_signed_in,
        ) {
            (_, Some(true)) => ("Signed in", StatusBadgeTone::Success),
            (true, _) => ("Installed · Sign in optional", StatusBadgeTone::Warning),
            (false, _) => ("Not detected", StatusBadgeTone::Muted),
        };

        let pi_detection = PiDetection::from_probe(
            self.external_agent_probes.get(horsie_core::RUNTIME_PI),
            self.external_agents_probing,
        );
        let (pi_label, pi_tone) = match &pi_detection {
            PiDetection::NotFound => ("Not detected".to_string(), StatusBadgeTone::Muted),
            other => other.badge(),
        };

        let has_native = has_real_native_provider(&self.provider_configs);
        let (native_label, native_tone) = if has_native {
            ("Configured", StatusBadgeTone::Success)
        } else {
            ("None configured", StatusBadgeTone::Muted)
        };

        let avatar = render_bot_avatar(
            "onboarding-welcome-ti-avatar",
            self.bot_avatar_path(&self.ti_bot),
            &self.ti_bot.icon,
            56.0,
            theme.border,
            theme.secondary,
            theme.foreground,
        );

        let status_row = |icon: IconName, name: &'static str, detail: &'static str, badge_label: SharedString, tone: StatusBadgeTone| {
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(
                            Icon::new(icon)
                                .size(px(16.0))
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(detail),
                                ),
                        ),
                )
                .child(settings_status_badge(badge_label, tone, theme))
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(avatar)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Welcome to Horsie"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(
                                        "Connect an external agent CLI, add an API key or local model, \
                                         or explore offline with Demo Mode.",
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .p_4()
                    .rounded_lg()
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Detected Environment"),
                    )
                    .child(status_row(
                        IconName::SquareTerminal,
                        "Claude Code CLI",
                        "Local coding agent runtime",
                        cc_label.into(),
                        cc_tone,
                    ))
                    .child(settings_divider(theme))
                    .child(status_row(
                        IconName::SquareTerminal,
                        "Antigravity (agy)",
                        "Local Gemini coding agent runtime",
                        agy_label.into(),
                        agy_tone,
                    ))
                    .child(settings_divider(theme))
                    .child(status_row(
                        IconName::SquareTerminal,
                        "Pi Agent (pi)",
                        "Local multi-provider coding agent runtime",
                        pi_label.into(),
                        pi_tone,
                    ))
                    .child(settings_divider(theme))
                    .child(status_row(
                        IconName::Settings2,
                        "Native Providers",
                        "Anthropic, OpenAI / Ollama / oMLX, Vertex AI",
                        native_label.into(),
                        native_tone,
                    )),
            )
            .into_any_element()
    }

    fn render_onboarding_runtime_step(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cc_probe = self.external_agent_probes.get(horsie_core::RUNTIME_CLAUDE_CODE);
        let agy_probe = self.external_agent_probes.get(horsie_core::RUNTIME_AGY);

        let cc_selected = matches!(
            self.onboarding.selected_runtime,
            Some(OnboardingRuntimeChoice::ClaudeCode { .. })
        );
        let agy_selected = matches!(
            self.onboarding.selected_runtime,
            Some(OnboardingRuntimeChoice::Agy { .. })
        );
        let pi_selected = matches!(
            self.onboarding.selected_runtime,
            Some(OnboardingRuntimeChoice::Pi { .. })
        );
        let byok_selected = matches!(
            self.onboarding.selected_runtime,
            Some(OnboardingRuntimeChoice::NativeByok { .. })
        );

        let (cc_status_label, cc_status_tone) = match (
            cc_probe.is_some_and(|p| p.available),
            self.onboarding.cc_auth_token_configured,
        ) {
            (_, Some(true)) => ("Signed in", StatusBadgeTone::Success),
            (true, _) => ("Sign in required", StatusBadgeTone::Warning),
            (false, _) => ("Not installed", StatusBadgeTone::Muted),
        };
        let (agy_status_label, agy_status_tone) = match (
            agy_probe.is_some_and(|p| p.available),
            self.agy_auth_signed_in,
        ) {
            (_, Some(true)) => ("Signed in", StatusBadgeTone::Success),
            (true, _) => ("Sign in required", StatusBadgeTone::Warning),
            (false, _) => ("Not installed", StatusBadgeTone::Muted),
        };

        let render_model_pills = |prefix: &'static str,
                                  models: &'static [&'static str],
                                  current: &str,
                                  is_cc: bool,
                                  cx: &mut Context<Self>| {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .children(models.iter().map(|m| {
                    let model_id = (*m).to_string();
                    let active = current == *m;
                    let mut btn = Button::new(SharedString::from(format!(
                        "onboarding-{prefix}-model-{m}"
                    )))
                    .xsmall()
                    .label(*m);
                    if active {
                        btn = btn.primary();
                    } else {
                        btn = btn.outline();
                    }
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        if is_cc {
                            this.onboarding.cc_model = model_id.clone();
                            this.onboarding.selected_runtime =
                                Some(OnboardingRuntimeChoice::ClaudeCode {
                                    model: model_id.clone(),
                                });
                        } else {
                            this.onboarding.agy_model = model_id.clone();
                            this.onboarding.selected_runtime =
                                Some(OnboardingRuntimeChoice::Agy {
                                    model: model_id.clone(),
                                });
                        }
                        cx.notify();
                    }))
                }))
        };

        let cc_card = div()
            .w_full()
            .p_3p5()
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(if cc_selected {
                theme.primary
            } else {
                theme.border
            })
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::SquareTerminal).size(px(15.0)).text_color(theme.foreground))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Claude Code"),
                            )
                            .child(settings_status_badge(cc_status_label, cc_status_tone, theme)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(self.onboarding.cc_auth_token_configured != Some(true), |el| {
                                el.child(
                                    Button::new("onboarding-cc-sign-in-btn")
                                        .outline()
                                        .xsmall()
                                        .label(if self.onboarding.cc_auth_busy {
                                            "Starting…"
                                        } else {
                                            "Sign In"
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.start_onboarding_claude_code_sign_in(window, cx);
                                        })),
                                )
                            })
                            .child(
                                {
                                    let mut btn = Button::new("onboarding-select-cc-btn")
                                        .xsmall()
                                        .label(if cc_selected { "Selected" } else { "Select" });
                                    if cc_selected {
                                        btn = btn.primary();
                                    } else {
                                        btn = btn.outline();
                                    }
                                    btn
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.onboarding.selected_runtime =
                                        Some(OnboardingRuntimeChoice::ClaudeCode {
                                            model: this.onboarding.cc_model.clone(),
                                        });
                                    cx.notify();
                                })),
                            ),
                    ),
            )
            .child(render_model_pills(
                "cc",
                CC_QUICK_MODELS,
                &self.onboarding.cc_model,
                true,
                cx,
            ))
            .when_some(self.onboarding.cc_sign_in_attempt.as_ref(), |el, _| {
                el.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.onboarding_cc_code_input).small()),
                        )
                        .child(
                            Button::new("onboarding-cc-submit-code-btn")
                                .primary()
                                .xsmall()
                                .label("Submit Code")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_onboarding_claude_code_code(window, cx);
                                })),
                        )
                        .child(
                            Button::new("onboarding-cc-cancel-code-btn")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_onboarding_claude_code_sign_in(window, cx);
                                })),
                        ),
                )
            })
            .when_some(self.onboarding.cc_auth_error.as_ref(), |el, err| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(Hsla::from(rgb(0xf85149)))
                        .child(err.clone()),
                )
            });

        let agy_card = div()
            .w_full()
            .p_3p5()
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(if agy_selected {
                theme.primary
            } else {
                theme.border
            })
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::SquareTerminal).size(px(15.0)).text_color(theme.foreground))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Antigravity (agy)"),
                            )
                            .child(settings_status_badge(agy_status_label, agy_status_tone, theme)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(self.agy_auth_signed_in != Some(true), |el| {
                                el.child(
                                    Button::new("onboarding-agy-sign-in-btn")
                                        .outline()
                                        .xsmall()
                                        .label(if self.agy_auth_busy {
                                            "Starting…"
                                        } else {
                                            "Sign In"
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.start_agy_sign_in(window, cx);
                                        })),
                                )
                            })
                            .child(
                                {
                                    let mut btn = Button::new("onboarding-select-agy-btn")
                                        .xsmall()
                                        .label(if agy_selected { "Selected" } else { "Select" });
                                    if agy_selected {
                                        btn = btn.primary();
                                    } else {
                                        btn = btn.outline();
                                    }
                                    btn
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.onboarding.selected_runtime =
                                        Some(OnboardingRuntimeChoice::Agy {
                                            model: this.onboarding.agy_model.clone(),
                                        });
                                    cx.notify();
                                })),
                            ),
                    ),
            )
            .child(render_model_pills(
                "agy",
                AGY_QUICK_MODELS,
                &self.onboarding.agy_model,
                false,
                cx,
            ))
            .when_some(self.agy_sign_in_attempt.as_ref(), |el, _| {
                el.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.agy_sign_in_code_input).small()),
                        )
                        .child(
                            Button::new("onboarding-agy-submit-code-btn")
                                .primary()
                                .xsmall()
                                .label("Submit Code")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_agy_sign_in_code(window, cx);
                                })),
                        )
                        .child(
                            Button::new("onboarding-agy-cancel-code-btn")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_agy_sign_in(window, cx);
                                })),
                        ),
                )
            })
            .when_some(self.agy_auth_error.as_ref(), |el, err| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(Hsla::from(rgb(0xf85149)))
                        .child(err.clone()),
                )
            });

        let pi_probe = self.external_agent_probes.get(horsie_core::RUNTIME_PI);
        let pi_detection = PiDetection::from_probe(pi_probe, self.external_agents_probing);
        let pi_found = pi_detection.is_found();
        let (pi_badge_label, pi_badge_tone) = pi_detection.badge();
        let pi_detail_is_error = matches!(pi_detection, PiDetection::ProbeError { .. });
        let pi_model_pills = pi_found.then(|| {
            let current = self.onboarding.pi_model.trim().to_string();
            // An unset model runs on `external_agents.pi.default_model`, else Pi's own default.
            let default_label: SharedString = match self
                .external_agents
                .pi
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                Some(m) => format!("Default ({m})").into(),
                None => "Pi default".into(),
            };
            let options = std::iter::once((String::new(), default_label)).chain(
                pi_quick_models(pi_probe, &current)
                    .into_iter()
                    .map(|m| (m.clone(), SharedString::from(m))),
            );
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .children(options.enumerate().map(|(ix, (model_id, label))| {
                    let mut btn =
                        Button::new(SharedString::from(format!("onboarding-pi-model-{ix}")))
                            .xsmall()
                            .label(label);
                    btn = if current == model_id {
                        btn.primary()
                    } else {
                        btn.outline()
                    };
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.onboarding.select_pi(Some(model_id.clone()));
                        cx.notify();
                    }))
                }))
        });

        let pi_card = div()
            .w_full()
            .p_3p5()
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(if pi_selected {
                theme.primary
            } else {
                theme.border
            })
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::SquareTerminal).size(px(15.0)).text_color(theme.foreground))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Pi Agent (pi)"),
                            )
                            .child(settings_status_badge(pi_badge_label, pi_badge_tone, theme)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("onboarding-pi-recheck-btn")
                                    .outline()
                                    .xsmall()
                                    .label(if self.external_agents_probing {
                                        "Checking…"
                                    } else {
                                        "Re-check"
                                    })
                                    .disabled(self.external_agents_probing)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.probe_external_agents(window, cx);
                                    })),
                            )
                            .child(
                                {
                                    let mut btn = Button::new("onboarding-select-pi-btn")
                                        .xsmall()
                                        .label(if pi_selected { "Selected" } else { "Select" })
                                        .disabled(!pi_found && !pi_selected);
                                    if pi_selected {
                                        btn = btn.primary();
                                    } else {
                                        btn = btn.outline();
                                    }
                                    btn
                                }
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.onboarding.select_pi(None);
                                    cx.notify();
                                })),
                            ),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(if pi_detail_is_error {
                        Hsla::from(rgb(0xf85149))
                    } else {
                        theme.muted_foreground
                    })
                    .child(pi_detection.detail()),
            )
            .children(pi_model_pills);

        let active_byok = self.onboarding.byok_provider;
        let byok_pills = div().flex().items_center().gap_1p5().children(
            [
                ByokProvider::Anthropic,
                ByokProvider::OpenAi,
                ByokProvider::Vertex,
            ]
            .into_iter()
            .map(|p| {
                let mut btn = Button::new(SharedString::from(format!(
                    "onboarding-byok-tab-{}",
                    p.id()
                )))
                .xsmall()
                .label(p.label());
                if p == active_byok {
                    btn = btn.primary();
                } else {
                    btn = btn.outline();
                }
                btn.on_click(cx.listener(move |this, _, window, cx| {
                    if this.onboarding.byok_provider != p {
                        this.onboarding.byok_provider = p;
                        this.onboarding.feedback = None;
                        this.onboarding_api_key_input.update(cx, |inp, cx| {
                            inp.set_value(String::new(), window, cx);
                        });
                        this.onboarding_base_url_input.update(cx, |inp, cx| {
                            inp.set_value(String::new(), window, cx);
                        });
                        this.onboarding_project_input.update(cx, |inp, cx| {
                            inp.set_value(String::new(), window, cx);
                        });
                        this.onboarding_model_input.update(cx, |inp, cx| {
                            inp.set_value(String::new(), window, cx);
                        });
                        cx.notify();
                    }
                }))
            }),
        );

        let byok_card = div()
            .w_full()
            .p_3p5()
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(if byok_selected {
                theme.primary
            } else {
                theme.border
            })
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Native BYOK / Local Model"),
                    )
                    .child(byok_pills),
            )
            .when(active_byok == ByokProvider::Anthropic, |el| {
                el.child(Input::new(&self.onboarding_api_key_input).small())
                    .child(Input::new(&self.onboarding_model_input).small())
            })
            .when(active_byok == ByokProvider::OpenAi, |el| {
                el.child(Input::new(&self.onboarding_base_url_input).small())
                    .child(Input::new(&self.onboarding_api_key_input).small())
                    .child(Input::new(&self.onboarding_model_input).small())
            })
            .when(active_byok == ByokProvider::Vertex, |el| {
                el.child(Input::new(&self.onboarding_project_input).small())
                    .child(Input::new(&self.onboarding_model_input).small())
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .when_some(self.onboarding.feedback.as_ref(), |el, (msg, is_err)| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(if *is_err {
                                            Hsla::from(rgb(0xf85149))
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(msg.clone()),
                                )
                            }),
                    )
                    .child(
                        Button::new("onboarding-byok-save-verify-btn")
                            .primary()
                            .xsmall()
                            .label(if self.onboarding.verifying {
                                "Verifying…"
                            } else {
                                "Save & Verify"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_and_verify_onboarding_byok(window, cx);
                            })),
                    ),
            );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("EXTERNAL AGENT CLIS"),
            )
            .child(cc_card)
            .child(agy_card)
            .child(pi_card)
            .child(
                div()
                    .pt_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("API KEY OR LOCAL MODEL"),
            )
            .child(byok_card)
            .into_any_element()
    }

    fn render_onboarding_ready_step(
        &self,
        theme: &Theme,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let choice = self
            .onboarding
            .selected_runtime
            .as_ref()
            .unwrap_or(&OnboardingRuntimeChoice::Demo);
        let avatar = render_bot_avatar(
            "onboarding-ready-ti-avatar",
            self.bot_avatar_path(&self.ti_bot),
            &self.ti_bot.icon,
            60.0,
            theme.border,
            theme.secondary,
            theme.foreground,
        );

        div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap_5()
            .py_4()
            .child(avatar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("You're ready to go"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("You can change your default runtime or add providers anytime in Settings."),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .max_w(px(420.0))
                    .p_4()
                    .rounded_lg()
                    .bg(theme.secondary)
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
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Default Runtime"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(choice.summary_title()),
                            ),
                    )
                    .child(settings_divider(theme))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Model"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(choice.summary_model()),
                            ),
                    ),
            )
            .when_some(
                self.onboarding.feedback.as_ref().filter(|(_, is_err)| *is_err),
                |el, (msg, _)| {
                    el.child(
                        div()
                            .w_full()
                            .max_w(px(420.0))
                            .text_xs()
                            .text_color(Hsla::from(rgb(0xf85149)))
                            .child(msg.clone()),
                    )
                },
            )
            .into_any_element()
    }

    fn render_onboarding_footer(
        &self,
        step: OnboardingStep,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let can_continue = match step {
            OnboardingStep::Welcome => true,
            OnboardingStep::ChooseRuntime => self.onboarding.can_continue_from_runtime(),
            OnboardingStep::Ready => true,
        };

        div()
            .w_full()
            .px_6()
            .py_3p5()
            .border_t_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(step != OnboardingStep::Welcome, |el| {
                        el.child(
                            Button::new("onboarding-back-btn")
                                .outline()
                                .small()
                                .label("Back")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.onboarding.go_back();
                                    cx.notify();
                                })),
                        )
                    })
                    .when(step != OnboardingStep::Ready, |el| {
                        el.child(
                            Button::new("onboarding-demo-btn")
                                .ghost()
                                .small()
                                .label("Skip & Try Demo Mode")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.onboarding.select_demo();
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(match step {
                OnboardingStep::Welcome | OnboardingStep::ChooseRuntime => Button::new(
                    "onboarding-continue-btn",
                )
                .primary()
                .small()
                .label("Continue")
                .disabled(!can_continue)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.onboarding.advance();
                    cx.notify();
                }))
                .into_any_element(),
                OnboardingStep::Ready => Button::new("onboarding-finish-btn")
                    .primary()
                    .small()
                    .label("Meet Horsie")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.finish_onboarding(window, cx);
                    }))
                    .into_any_element(),
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::AppSettings;
    use horsie_api::settings::ProviderKind;

    fn sample_provider(id: &str, api_key_set: bool, active: bool, project_id: Option<&str>) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            name: id.to_string(),
            kind: match id {
                "vertex" => ProviderKind::Vertex,
                "anthropic" => ProviderKind::Anthropic,
                _ => ProviderKind::OpenAi,
            },
            base_url: String::new(),
            api_key_set,
            models: Vec::new(),
            active,
            project_id: project_id.map(str::to_string),
            location: None,
            include_thoughts: None,
            adc_status: None,
            auth_style: None,
            thinking_mode: None,
            prompt_caching: None,
        }
    }

    #[test]
    fn trigger_auto_opens_only_on_fresh_unconfigured_install() {
        assert!(should_auto_open_wizard(false, false, false));
        assert!(!should_auto_open_wizard(true, false, false));
        assert!(!should_auto_open_wizard(false, true, false));
        assert!(!should_auto_open_wizard(false, false, true));
        assert!(!should_auto_open_wizard(true, true, true));
    }

    #[test]
    fn startup_decision_handles_transient_errors_default_target_and_pi() {
        // Fresh install with confirmed false probes -> open wizard.
        assert_eq!(
            decide_startup_onboarding(false, false, false, Some(false), Some(false), false),
            StartupOnboardingDecision::OpenWizard
        );
        // Transient auth probe error (None) -> do NOT auto-open or mark completed.
        assert_eq!(
            decide_startup_onboarding(false, false, false, None, Some(false), false),
            StartupOnboardingDecision::DoNothing
        );
        assert_eq!(
            decide_startup_onboarding(false, false, false, Some(false), None, false),
            StartupOnboardingDecision::DoNothing
        );
        assert_eq!(
            decide_startup_onboarding(false, false, false, None, None, false),
            StartupOnboardingDecision::DoNothing
        );
        // Existing non-demo default target -> silently mark completed.
        assert!(has_non_demo_default_target(Some(&AgentTarget::claude_code(None))));
        assert!(has_non_demo_default_target(Some(&AgentTarget::agy(None))));
        assert!(has_non_demo_default_target(Some(&AgentTarget::native("anthropic", "claude-sonnet-4-20250514"))));
        assert!(!has_non_demo_default_target(Some(&AgentTarget::native(DEMO_PROVIDER_ID, DEMO_MODEL_ID))));
        assert!(!has_non_demo_default_target(None));
        assert_eq!(
            decide_startup_onboarding(false, false, true, None, None, false),
            StartupOnboardingDecision::MarkCompletedSilently
        );
        // Available pi CLI or confirmed signed-in CLI -> silently mark completed.
        assert_eq!(
            decide_startup_onboarding(false, false, false, None, None, true),
            StartupOnboardingDecision::MarkCompletedSilently
        );
        assert_eq!(
            decide_startup_onboarding(false, false, false, Some(true), None, false),
            StartupOnboardingDecision::MarkCompletedSilently
        );
        assert_eq!(
            decide_startup_onboarding(false, false, false, None, Some(true), false),
            StartupOnboardingDecision::MarkCompletedSilently
        );
        // Already completed -> do nothing.
        assert_eq!(
            decide_startup_onboarding(true, false, false, Some(false), Some(false), false),
            StartupOnboardingDecision::DoNothing
        );
    }

    #[test]
    fn has_real_native_provider_ignores_demo_and_detects_keys_or_vertex() {
        assert!(!has_real_native_provider(&[]));
        assert!(!has_real_native_provider(&[sample_provider("demo", false, true, None)]));
        assert!(!has_real_native_provider(&[sample_provider("openai", false, false, None)]));
        assert!(has_real_native_provider(&[sample_provider("anthropic", true, false, None)]));
        assert!(has_real_native_provider(&[sample_provider("openai", false, true, None)]));
        assert!(has_real_native_provider(&[sample_provider("vertex", false, false, Some("my-proj"))]));
    }

    #[test]
    fn step_navigation_and_demo_choice() {
        let mut state = OnboardingState::default();
        assert_eq!(state.step, OnboardingStep::Welcome);
        assert!(!state.can_continue_from_runtime());

        state.go_back();
        assert_eq!(state.step, OnboardingStep::Welcome);

        state.advance();
        assert_eq!(state.step, OnboardingStep::ChooseRuntime);

        state.advance();
        assert_eq!(state.step, OnboardingStep::Ready);

        state.advance();
        assert_eq!(state.step, OnboardingStep::Ready);

        state.go_back();
        assert_eq!(state.step, OnboardingStep::ChooseRuntime);

        state.select_demo();
        assert_eq!(state.step, OnboardingStep::Ready);
        assert_eq!(state.selected_runtime, Some(OnboardingRuntimeChoice::Demo));
        assert_eq!(
            state.selected_agent_target(),
            AgentTarget::native(DEMO_PROVIDER_ID, DEMO_MODEL_ID)
        );
    }

    fn pi_probe(
        available: bool,
        path: Option<&str>,
        version: Option<&str>,
        models: &[&str],
        default_model: Option<&str>,
        error: Option<&str>,
    ) -> RuntimeProbeInfo {
        RuntimeProbeInfo {
            runtime_id: horsie_core::RUNTIME_PI.to_string(),
            available,
            resolved_binary_path: path.map(str::to_string),
            version: version.map(str::to_string),
            discovered_models: models.iter().map(|m| m.to_string()).collect(),
            default_model: default_model.map(str::to_string),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn pi_detection_covers_detected_not_found_and_probe_error() {
        assert_eq!(PiDetection::from_probe(None, true), PiDetection::Probing);
        assert_eq!(PiDetection::from_probe(None, false), PiDetection::NotChecked);
        assert!(!PiDetection::NotChecked.is_found());

        let found = pi_probe(true, Some("/Users/me/.local/bin/pi"), Some("1.12.0"), &[], None, None);
        let det = PiDetection::from_probe(Some(&found), true);
        assert!(det.is_found());
        assert_eq!(det.badge(), ("Installed · v1.12.0".to_string(), StatusBadgeTone::Success));
        assert_eq!(det.detail(), "Found 'pi' at /Users/me/.local/bin/pi");

        let found_warn = pi_probe(true, Some("/opt/pi"), None, &[], None, Some("timed out"));
        let det = PiDetection::from_probe(Some(&found_warn), false);
        assert_eq!(det.badge().0, "Installed");
        assert_eq!(det.detail(), "Found 'pi' at /opt/pi · Model list unavailable: timed out");

        let missing = pi_probe(false, None, None, &[], None, Some("Pi CLI ('pi') not found"));
        let det = PiDetection::from_probe(Some(&missing), false);
        assert_eq!(det, PiDetection::NotFound);
        assert_eq!(det.badge(), ("Not installed".to_string(), StatusBadgeTone::Muted));
        assert_eq!(det.detail(), PI_INSTALL_HINT);

        let broken = pi_probe(
            false,
            Some("/Users/me/.local/bin/pi"),
            None,
            &[],
            None,
            Some("Found 'pi' at /Users/me/.local/bin/pi, but `pi --version` failed: env: node: No such file or directory"),
        );
        let det = PiDetection::from_probe(Some(&broken), false);
        assert!(!det.is_found());
        assert_eq!(det.badge(), ("Error".to_string(), StatusBadgeTone::Error));
        assert!(det.detail().contains("`pi --version` failed: env: node"));

        let broken_no_msg = pi_probe(false, Some("/x/pi"), None, &[], None, None);
        assert_eq!(
            PiDetection::from_probe(Some(&broken_no_msg), false).detail(),
            "`pi --version` failed."
        );
    }

    #[test]
    fn pi_quick_models_dedupe_cap_and_keep_selection() {
        assert!(pi_quick_models(None, "").is_empty());
        assert_eq!(pi_quick_models(None, " custom/m "), vec!["custom/m"]);

        let probe = pi_probe(
            true,
            Some("/x/pi"),
            None,
            &[" openai/gpt-5 ", "openai/gpt-5", "", "anthropic/claude-sonnet-4", "google/gemini-2.5-pro", "x/y"],
            Some("anthropic/claude-sonnet-4"),
            None,
        );
        assert_eq!(
            pi_quick_models(Some(&probe), ""),
            vec!["openai/gpt-5", "anthropic/claude-sonnet-4", "google/gemini-2.5-pro"]
        );
        assert_eq!(
            pi_quick_models(Some(&probe), "x/y"),
            vec!["openai/gpt-5", "anthropic/claude-sonnet-4", "google/gemini-2.5-pro", "x/y"]
        );
        assert_eq!(pi_quick_models(Some(&probe), "openai/gpt-5").len(), PI_MAX_QUICK_MODELS);
    }

    #[test]
    fn selecting_pi_and_finishing_yields_enabled_pi_default_target() {
        let mut state = OnboardingState::default();
        state.advance();

        // Default model: keeps Pi's configured/discovered default.
        state.feedback = Some(("stale".to_string(), true));
        state.select_pi(None);
        assert!(state.can_continue_from_runtime());
        assert_eq!(state.feedback, None);
        assert_eq!(state.selected_agent_target(), AgentTarget::pi(None));
        let choice = state.selected_runtime.clone().unwrap();
        assert_eq!(choice.summary_title(), "Pi Agent");
        assert_eq!(choice.summary_model(), "Default");

        // Explicit model pill.
        state.select_pi(Some(" openai/gpt-5 ".to_string()));
        assert_eq!(state.pi_model, "openai/gpt-5");
        assert_eq!(
            state.selected_agent_target(),
            AgentTarget::pi(Some("openai/gpt-5".to_string()))
        );
        // Re-selecting the card keeps the chosen model; "Default" pill clears it.
        state.select_pi(None);
        assert_eq!(state.pi_model, "openai/gpt-5");
        state.select_pi(Some(String::new()));
        assert_eq!(state.selected_agent_target(), AgentTarget::pi(None));

        state.advance();
        assert_eq!(state.step, OnboardingStep::Ready);

        // Finish enables external_agents.pi exactly once, and nothing else.
        let mut ext = ExternalAgentsConfig::default();
        assert!(!ext.pi.enabled);
        let choice = state.selected_runtime.clone().unwrap();
        assert!(choice.enable_runtime(&mut ext));
        assert!(ext.pi.enabled);
        assert!(!ext.claude_code.enabled);
        assert!(!ext.agy.enabled);
        assert!(!choice.enable_runtime(&mut ext));

        // The saved default round-trips as a Pi target.
        let target = state.selected_agent_target();
        assert_eq!(target.runtime_id(), horsie_core::RUNTIME_PI);
        assert!(has_non_demo_default_target(Some(&target)));
    }

    #[test]
    fn enable_runtime_only_touches_external_cli_choices() {
        let mut ext = ExternalAgentsConfig::default();
        assert!(OnboardingRuntimeChoice::ClaudeCode { model: String::new() }.enable_runtime(&mut ext));
        assert!(ext.claude_code.enabled);
        assert!(OnboardingRuntimeChoice::Agy { model: String::new() }.enable_runtime(&mut ext));
        assert!(ext.agy.enabled);

        let mut ext = ExternalAgentsConfig::default();
        let before = ext.clone();
        assert!(!OnboardingRuntimeChoice::Demo.enable_runtime(&mut ext));
        assert!(!OnboardingRuntimeChoice::NativeByok {
            provider: ByokProvider::Anthropic,
            model: String::new(),
        }
        .enable_runtime(&mut ext));
        assert_eq!(ext, before);
    }

    #[test]
    fn advancing_to_ready_clears_stale_feedback() {
        let mut state = OnboardingState::default();
        state.advance();
        state.feedback = Some(("Failed to save provider: boom".to_string(), true));
        state.advance();
        assert_eq!(state.feedback, None);
    }

    #[test]
    fn onboarding_completed_persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("horsie-onboarding-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let default_settings = AppSettings::load(&dir);
        assert!(!default_settings.onboarding_completed);

        let mut settings = default_settings;
        settings.onboarding_completed = true;
        settings.save(&dir).expect("save settings");

        let reloaded = AppSettings::load(&dir);
        assert!(reloaded.onboarding_completed);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
