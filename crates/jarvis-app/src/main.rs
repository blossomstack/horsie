extern crate gpui_kit as gpui;

mod app;
mod bot_inbox_tool;
mod issue_autocomplete;
mod jarvis_tools;
mod quick_switcher;
mod server_bridge;
mod settings;
mod settings_ui;
mod space_bot_tools;
mod stats_view;
mod system_tray;
mod timeline;
mod usage;

use app::JarvisApp;
use bot_inbox_tool::BotInboxExtension;
use gpui::{
    App, AssetSource, Bounds, SharedString, WindowBounds, WindowOptions, prelude::*, px, size,
};
use gpui_kit::assets::Assets;
use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use jarvis_tools::{JarvisAdminContext, JarvisAdminExtension, JarvisStateChange};
use space_bot_tools::SpaceBotExtension;
use jarvis_client::JarvisClient;
use jarvis_core::{Agent, ExtensionHost, MetricsStore, ProviderRegistry, ToolRegistry};
use jarvis_extensions::{
    ComputerControlExtension, CoreToolsExtension, McpManager, MetricsExtension,
    PluginHooksExtension, ProjectContextExtension, ScheduleExtension, SessionStore,
    SessionStoreExtension, SqliteMetricsStore, backfill_metrics_from_session_store,
    resolve_session_subagent_profile,
};
use jarvis_providers::{AnthropicProvider, OpenAiCompatibleProvider, VertexProvider};
use jarvis_server::runtime::ServerState;
use jarvis_server::settings::ServerSettings;
use jarvis_server::{ServerConfig, ServerHandle, start_server_with_state};
use settings::{AppSettings, ServerMode};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};

const BRAIN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 18V5"/><path d="M15 13a4.17 4.17 0 0 1-3-4 4.17 4.17 0 0 1-3 4"/><path d="M17.598 6.5A3 3 0 1 0 12 5a3 3 0 1 0-5.598 1.5"/><path d="M17.997 5.125a4 4 0 0 1 2.526 5.77"/><path d="M18 18a4 4 0 0 0 2-7.464"/><path d="M19.967 17.483A4 4 0 1 1 12 18a4 4 0 1 1-7.967-.517"/><path d="M6 18a4 4 0 0 1-2-7.464"/><path d="M6.003 5.125a4 4 0 0 0-2.526 5.77"/></svg>"#;
const JARVIS_ICON_SVG: &[u8] = include_bytes!("../assets/jarvis-icon.svg");
const JARVIS_ICON_PNG: &[u8] = include_bytes!("../assets/jarvis-icon.png");

#[cfg(target_os = "macos")]
fn set_macos_dock_icon() {
    use objc2::AnyThread;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{MainThreadMarker, NSData};

    if let Some(mtm) = MainThreadMarker::new() {
        let data = NSData::with_bytes(JARVIS_ICON_PNG);
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(mtm);
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
        }
    }
}

struct JarvisAssets;

impl AssetSource for JarvisAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if path == "icons/brain.svg" {
            return Ok(Some(Cow::Borrowed(BRAIN_SVG)));
        }
        if path == "icons/jarvis.svg" {
            return Ok(Some(Cow::Borrowed(JARVIS_ICON_SVG)));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Assets.list(path)
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime"),
    );

    let instance = jarvis_core::resolve_instance_config();
    jarvis_core::set_data_dir(instance.data_dir.clone());
    let data_dir = instance.data_dir;
    let window_title = instance.window_title;
    tracing::info!(
        data_dir = %data_dir.display(),
        window_title = %window_title,
        "starting Jarvis instance"
    );

    let store = SessionStore::open(&data_dir).expect("failed to initialize session store");
    let metrics: Arc<dyn MetricsStore> =
        SqliteMetricsStore::open_in_data_dir(&data_dir).expect("failed to initialize metrics store");
    store.set_metrics_store(metrics.clone());
    {
        let backfill_store = store.clone();
        let backfill_metrics = metrics.clone();
        runtime.spawn_blocking(move || {
            if let Err(err) = backfill_metrics_from_session_store(
                &backfill_store,
                backfill_metrics.as_ref(),
                usage::estimate_turn_cost_usd,
            ) {
                tracing::warn!(error = %err, "failed to backfill baseline metrics");
            }
            if let Err(err) = backfill_store.backfill_issue_session_links() {
                tracing::warn!(error = %err, "failed to backfill issue session links");
            }
        });
    }
    let _pid_guard = match jarvis_core::InstancePidGuard::acquire(&data_dir) {
        Ok(guard) => {
            tracing::debug!(
                pid = guard.pid(),
                pid_file = %guard.pid_path().display(),
                "recorded Jarvis instance PID file"
            );
            Some(guard)
        }
        Err(err) => {
            tracing::warn!(
                data_dir = %data_dir.display(),
                error = %err,
                "failed to write Jarvis instance PID file"
            );
            None
        }
    };
    let app_settings = AppSettings::load(&data_dir);
    let _ = store.purge_expired_archived_sessions(app_settings.archive_retention_days);
    let initial_theme = app_settings.theme.clone();
    let initial_thinking = app_settings.thinking_level;
    let initial_permission_mode = app_settings.permission_mode;
    let initial_classifier = app_settings.classifier.clone();
    let initial_space_id = app_settings.last_space_id.clone();
    let initial_archive_retention_days = app_settings.archive_retention_days;
    let initial_max_subagents_per_session = app_settings.max_subagents_per_session;
    let initial_global_hotkey = app_settings.global_hotkey;
    let initial_server_config = app_settings.server.clone();

    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();

    let vertex_provider = Arc::new(VertexProvider::new(app_settings.vertex));
    let openai_provider = Arc::new(OpenAiCompatibleProvider::new(app_settings.openai));
    let anthropic_provider = Arc::new(AnthropicProvider::new(app_settings.anthropic));
    let custom_openai_providers: Vec<Arc<OpenAiCompatibleProvider>> = app_settings
        .custom_openai
        .into_iter()
        .map(|cfg| Arc::new(OpenAiCompatibleProvider::new(cfg)))
        .collect();

    providers.register(vertex_provider.clone());
    providers.register(openai_provider.clone());
    providers.register(anthropic_provider.clone());
    for custom in &custom_openai_providers {
        providers.register(custom.clone());
    }

    let (state_changes_tx, _) = tokio::sync::broadcast::channel::<JarvisStateChange>(64);
    let admin_ctx = JarvisAdminContext::new(
        store.clone(),
        data_dir.clone(),
        vertex_provider.clone(),
        openai_provider.clone(),
        anthropic_provider.clone(),
        state_changes_tx.clone(),
    );

    let extensions = ExtensionHost::new(tools, providers.clone());
    extensions
        .register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .expect("failed to register SessionStoreExtension");
    extensions
        .register_extension(Arc::new(ProjectContextExtension::new(store.clone())))
        .expect("failed to register ProjectContextExtension");
    extensions
        .register_extension(Arc::new(CoreToolsExtension))
        .expect("failed to register CoreToolsExtension");
    extensions
        .register_extension(Arc::new(ScheduleExtension::new(store.clone())))
        .expect("failed to register ScheduleExtension");
    extensions
        .register_extension(Arc::new(JarvisAdminExtension::new(admin_ctx.clone())))
        .expect("failed to register JarvisAdminExtension");
    extensions
        .register_extension(Arc::new(SpaceBotExtension::new(admin_ctx)))
        .expect("failed to register SpaceBotExtension");
    extensions
        .register_extension(Arc::new(BotInboxExtension::new(store.clone())))
        .expect("failed to register BotInboxExtension");
    extensions
        .register_extension(Arc::new(ComputerControlExtension::new(store.clone())))
        .expect("failed to register ComputerControlExtension");
    extensions
        .register_extension(Arc::new(MetricsExtension::new(
            store.clone(),
            metrics.clone(),
            Arc::new(usage::estimate_turn_cost_usd),
        )))
        .expect("failed to register MetricsExtension");
    // Register PluginHooksExtension AFTER SpaceBotExtension / ComputerControlExtension
    // so built-in security gates always run first and can never be weakened by plugin hooks.
    extensions
        .register_extension(Arc::new(PluginHooksExtension::new(store.clone())))
        .expect("failed to register PluginHooksExtension");

    let agent = Agent::new(extensions.clone());
    let policy_store = store.clone();
    agent.set_space_policy_resolver(Arc::new(move |session_id| {
        Some(policy_store.space_policy_for_session(session_id))
    }));
    let subagent_store = store.clone();
    agent.set_subagent_profile_resolver(Arc::new(move |session_id, agent_name| {
        resolve_session_subagent_profile(&subagent_store, session_id, agent_name)
    }));
    let pending_store = store.clone();
    agent.set_pending_messages_drainer(Arc::new(move |session_id| {
        pending_store
            .drain_pending_messages(session_id)
            .unwrap_or_default()
    }));
    let mcp_manager = McpManager::new(store.clone());
    agent.set_session_tool_provider(mcp_manager.clone());

    let extension_names = extensions.extension_names();

    // Closure owned by main.rs to start an embedded loopback jarvis-server on demand
    // (on boot in Local Mode, or if the user switches back from Remote Mode to Local Mode).
    // JarvisApp itself holds ZERO SessionStore / MetricsStore / McpManager / Agent handles!
    let local_server_starter: Arc<dyn Fn() -> anyhow::Result<ServerHandle> + Send + Sync> = {
        let rt = runtime.clone();
        let data_dir = data_dir.clone();
        let store = store.clone();
        let metrics = metrics.clone();
        let mcp_manager = mcp_manager.clone();
        let providers = providers.clone();
        let extensions = extensions.clone();
        let agent = agent.clone();
        let state_changes_tx = state_changes_tx.clone();
        Arc::new(move || {
            let server_settings = ServerSettings::load(&data_dir);
            let ephemeral_token = format!("jvs_local_{}", uuid::Uuid::new_v4().simple());
            let srv_cfg = ServerConfig::local_ephemeral(data_dir.clone(), Some(ephemeral_token));
            let data_dir = data_dir.clone();
            let store = store.clone();
            let metrics = metrics.clone();
            let mcp_manager = mcp_manager.clone();
            let providers = providers.clone();
            let extensions = extensions.clone();
            let agent = agent.clone();
            let mut state_rx = state_changes_tx.subscribe();
            rt.block_on(async move {
                let server_state = ServerState::from_shared_components(
                    data_dir,
                    store,
                    metrics,
                    mcp_manager,
                    providers,
                    extensions,
                    agent,
                    server_settings,
                    true,
                );
                // Bridge JarvisAdminExtension / SpaceBotExtension state changes into SSE broadcasts
                let bridge_state = server_state.clone();
                let bridge_shutdown = server_state.shutdown.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = bridge_shutdown.cancelled() => break,
                            ev = state_rx.recv() => {
                                match ev {
                                    Ok(JarvisStateChange::SettingsUpdated) => {
                                        bridge_state.emit_settings_updated();
                                    }
                                    Ok(JarvisStateChange::SpacesUpdated) => {
                                        bridge_state.emit_spaces_updated(None);
                                    }
                                    Ok(JarvisStateChange::BotsUpdated) => {
                                        bridge_state.emit_bots_updated(None, None);
                                    }
                                    Ok(JarvisStateChange::SessionsUpdated) => {
                                        bridge_state.emit_sessions_updated(None, None);
                                    }
                                    Ok(JarvisStateChange::IssuesUpdated) => {
                                        bridge_state.emit_issues_updated(None, None);
                                    }
                                    Ok(JarvisStateChange::BotInboxUpdated { bot_id }) => {
                                        let space_id = bridge_state
                                            .store
                                            .get_bot(&bot_id)
                                            .ok()
                                            .flatten()
                                            .map(|b| b.space_id)
                                            .unwrap_or_default();
                                        bridge_state.emit_bot_inbox_updated(space_id, bot_id);
                                    }
                                    Ok(_) => {}
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        }
                    }
                });
                start_server_with_state(srv_cfg, server_state).await
            })
        })
    };

    // Start local in-process loopback jarvis-server in Local mode (default),
    // or connect directly to remote_url in Remote mode.
    let local_server_handle: Arc<Mutex<Option<ServerHandle>>> = Arc::new(Mutex::new(None));
    let initial_client: Option<JarvisClient> = match initial_server_config.mode {
        ServerMode::Local => match (local_server_starter)() {
            Ok(handle) => {
                let base_url = handle.base_url();
                let tok = handle.token().map(str::to_string);
                tracing::info!(url = %base_url, "started local embedded jarvis-server");
                *local_server_handle.lock().expect("local_server lock") = Some(handle);
                JarvisClient::new(&base_url, tok).ok()
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to start local embedded jarvis-server");
                None
            }
        },
        ServerMode::Remote => {
            let url = initial_server_config.remote_url.trim();
            if url.is_empty() {
                tracing::warn!("remote server mode selected with empty URL");
                None
            } else {
                match JarvisClient::new(url, initial_server_config.remote_token.clone()) {
                    Ok(c) => {
                        tracing::info!(url = %c.base_url(), "configured remote jarvis-server client");
                        Some(c)
                    }
                    Err(err) => {
                        tracing::warn!(url = %url, error = %err, "invalid remote jarvis-server URL");
                        None
                    }
                }
            }
        }
    };

    let mcp_manager_exit = mcp_manager.clone();
    let local_server_exit = local_server_handle.clone();
    let runtime_exit = runtime.clone();

    let app = gpui_kit::application().with_assets(JarvisAssets);
    app.on_reopen(|_cx| {
        system_tray::show_main_windows();
    });
    app.run(move |cx: &mut App| {
            gpui_kit::init(cx);
            let quit_mcp = mcp_manager.clone();
            let quit_srv = local_server_handle.clone();
            let quit_rt = runtime.clone();
            cx.on_app_quit(move |_cx| {
                let mcp = quit_mcp.clone();
                let srv = quit_srv.clone();
                let rt = quit_rt.clone();
                async move {
                    let handle = srv.lock().ok().and_then(|mut g| g.take());
                    let _ = rt
                        .spawn(async move {
                            if let Some(h) = handle {
                                let _ = h.shutdown().await;
                            }
                            mcp.stop_all().await;
                        })
                        .await;
                }
            })
            .detach();
            #[cfg(target_os = "macos")]
            set_macos_dock_icon();
            let tray_rx = system_tray::init_system_tray(
                JARVIS_ICON_PNG,
                initial_global_hotkey,
                &window_title,
            );
            JarvisApp::register_keybindings(cx);
            JarvisApp::register_menus(cx);
        let mode = if initial_theme == "light" {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        Theme::change(mode, None, cx);

        let bounds = Bounds::centered(None, size(px(1200.0), px(800.0)), cx);
        let data_dir = data_dir.clone();
        let window_title = window_title.clone();
        let runtime = runtime.clone();
        let vertex_provider = vertex_provider.clone();
        let openai_provider = openai_provider.clone();
        let anthropic_provider = anthropic_provider.clone();
        let providers = providers.clone();
        let custom_openai_providers = custom_openai_providers.clone();
        let extension_names = extension_names.clone();
        let initial_theme = initial_theme.clone();
        let initial_classifier = initial_classifier.clone();
        let initial_space_id = initial_space_id.clone();
        let initial_server_config = initial_server_config.clone();
        let initial_client = initial_client.clone();
        let local_server_handle = local_server_handle.clone();
        let local_server_starter = local_server_starter.clone();
        let state_changes_tx = state_changes_tx.clone();

        let mut titlebar = TitleBar::title_bar_options();
        titlebar.title = Some(SharedString::from(window_title.clone()));

        let mut tray_rx = Some(tray_rx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(titlebar),
                ..Default::default()
            },
            cx,
            move |window, cx| {
                #[cfg(target_os = "macos")]
                window.on_window_should_close(cx, |_window, _cx| {
                    if system_tray::allow_quit() {
                        return true;
                    }
                    system_tray::hide_main_windows();
                    false
                });

                let tray_rx = tray_rx
                    .take()
                    .expect("tray receiver should only be consumed once");
                cx.new(|cx| {
                    JarvisApp::new(
                        data_dir,
                        window_title,
                        runtime,
                        providers,
                        vertex_provider,
                        openai_provider,
                        custom_openai_providers,
                        anthropic_provider,
                        extension_names,
                        state_changes_tx,
                        initial_theme,
                        initial_thinking,
                        initial_permission_mode,
                        initial_classifier,
                        initial_space_id,
                        initial_archive_retention_days,
                        initial_max_subagents_per_session,
                        initial_global_hotkey,
                        initial_server_config,
                        initial_client,
                        local_server_handle,
                        local_server_starter,
                        tray_rx,
                        window,
                        cx,
                    )
                })
            },
        )
        .detach_and_log_err(cx);

        cx.activate(true);
    });
    if let Some(handle) = local_server_exit.lock().ok().and_then(|mut g| g.take()) {
        let _ = runtime_exit.block_on(handle.shutdown());
    }
    runtime_exit.block_on(mcp_manager_exit.stop_all());
}
