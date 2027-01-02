extern crate gpui_kit as gpui;

mod app;
mod bot_avatar;
mod comms;
mod computer_control;
mod drafts;
mod issue_autocomplete;
mod issue_query;
mod notifications;
mod onboarding;
mod pages;
mod paste_staging;
mod platform_ui;
mod quick_switcher;
mod server_bridge;
mod settings;
mod settings_ui;
mod state_guards;
mod stats_view;
mod system_tray;
mod timeline;
mod updater;
mod usage;
mod user_inbox;

use app::TiApp;
use gpui::{
    App, AssetSource, Bounds, SharedString, WindowBounds, WindowOptions, prelude::*, px, size,
};
use gpui_kit::assets::AllAssets;
use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use horsie_client::TiClient;
use horsie_core::{Agent, ExtensionHost, MetricsStore, ProviderRegistry, ToolRegistry};
#[cfg(target_os = "macos")]
use computer_control::ComputerControlExtension;
use horsie_extensions::{
    McpManager, SessionStore, SqliteMetricsStore,
    backfill_metrics_from_session_store, resolve_session_subagent_profile,
};
use horsie_server::runtime::{ServerState, register_engine_extensions};
use horsie_server::settings::SettingsService;
use horsie_server::ti_tools::{TiAdminContext, TiStateChange};
use horsie_server::{EmbeddedServerHandle, start_embedded_server_with_state};
use settings::{
    AppSettings, ServerConnectionConfig, ServerMode, generate_local_token, resolve_bind_override,
};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const BRAIN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 18V5"/><path d="M15 13a4.17 4.17 0 0 1-3-4 4.17 4.17 0 0 1-3 4"/><path d="M17.598 6.5A3 3 0 1 0 12 5a3 3 0 1 0-5.598 1.5"/><path d="M17.997 5.125a4 4 0 0 1 2.526 5.77"/><path d="M18 18a4 4 0 0 0 2-7.464"/><path d="M19.967 17.483A4 4 0 1 1 12 18a4 4 0 1 1-7.967-.517"/><path d="M6 18a4 4 0 0 1-2-7.464"/><path d="M6.003 5.125a4 4 0 0 0-2.526 5.77"/></svg>"#;
const TI_ICON_SVG: &[u8] = include_bytes!("../assets/ti-icon.svg");
const TI_ICON_PNG: &[u8] = include_bytes!("../assets/AppIcon.png");

#[cfg(target_os = "macos")]
fn set_macos_dock_icon() {
    use objc2::AnyThread;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{MainThreadMarker, NSData};

    if let Some(mtm) = MainThreadMarker::new() {
        let data = NSData::with_bytes(TI_ICON_PNG);
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(mtm);
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
        }
    }
}

struct TiAssets;

impl AssetSource for TiAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if path == "icons/brain.svg" {
            return Ok(Some(Cow::Borrowed(BRAIN_SVG)));
        }
        if path == "icons/ti.svg" {
            return Ok(Some(Cow::Borrowed(TI_ICON_SVG)));
        }
        AllAssets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        AllAssets.list(path)
    }
}

fn maybe_run_migrate_subcommand() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("migrate-from-ti") {
        return None;
    }
    let mut from_arg: Option<String> = None;
    let mut to_arg: Option<String> = None;
    while let Some(arg) = args.next() {
        if arg == "--from" {
            from_arg = args.next();
        } else if let Some(val) = arg.strip_prefix("--from=") {
            from_arg = Some(val.to_string());
        } else if arg == "--to" {
            to_arg = args.next();
        } else if let Some(val) = arg.strip_prefix("--to=") {
            to_arg = Some(val.to_string());
        } else if arg == "-h" || arg == "--help" {
            println!(
                "Usage: horsie migrate-from-ti [--from <dir>] [--to <dir>]\n\
                 Non-destructively copies a legacy ~/.ti directory into ~/.horsie."
            );
            return Some(0);
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from);
    let cwd = std::env::current_dir().ok();
    let from_dir = horsie_core::expand_and_normalize_path(
        from_arg.as_deref().unwrap_or("~/.ti"),
        home.as_deref(),
        cwd.as_deref(),
    );
    let to_dir = horsie_core::expand_and_normalize_path(
        to_arg.as_deref().unwrap_or("~/.horsie"),
        home.as_deref(),
        cwd.as_deref(),
    );
    match horsie_extensions::migrate_from_ti(&from_dir, &to_dir) {
        Ok(report) => {
            println!(
                "Migrated {} -> {} ({} files copied, db: {}, root_migrated={})",
                report.from_dir.display(),
                report.to_dir.display(),
                report.files_copied,
                report.db_path.display(),
                report.root_migrated
            );
            Some(0)
        }
        Err(err) => {
            eprintln!("error: {err}");
            Some(1)
        }
    }
}

/// One app per data dir (#HorsieDev/213): the store, embedded server, schedulers and the
/// shutdown handshake all assume a single owner. A second launch asks the running instance to
/// show its window (`horsie.show`, polled with `horsie.shutdown`) and exits 0. That is how the
/// window comes back after hide-to-tray when the tray icon is out of sight; on macOS the OS
/// reactivates the app instead, and this only stops a second process started from a terminal.
///
/// When the owner is quitting (a pending `horsie.shutdown`, e.g. a deploy's quit → relaunch),
/// waits up to a minute for it to exit instead. The lock is an OS lock, released at exit even
/// after a crash, so it never goes stale. If the lock can't be taken at all (e.g. a filesystem
/// without locks), the app starts unprotected, as before.
fn acquire_instance_lock_or_exit(data_dir: &std::path::Path) -> Option<horsie_core::InstanceLock> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        match horsie_core::InstanceLock::try_acquire(data_dir) {
            Ok(Some(lock)) => return Some(lock),
            Ok(None) => {
                let owner_quitting = horsie_core::shutdown_request_path(data_dir).exists();
                if owner_quitting && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    continue;
                }
                if let Err(err) = horsie_core::request_show(data_dir) {
                    tracing::warn!(error = %err, "failed to ask the running instance to show");
                }
                tracing::info!(
                    data_dir = %data_dir.display(),
                    "another Horsie instance owns this data dir; asked it to show its window; exiting"
                );
                println!(
                    "Horsie is already running with data dir {}; showing its window.",
                    data_dir.display()
                );
                std::process::exit(0);
            }
            Err(err) => {
                tracing::warn!(
                    data_dir = %data_dir.display(),
                    error = %err,
                    "could not lock the data dir; starting without single-instance protection"
                );
                return None;
            }
        }
    }
}

fn main() {
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("horsie {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(code) = maybe_run_migrate_subcommand() {
        std::process::exit(code);
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // An app opened from Finder has no terminal, so stdout logs are lost; HORSIE_LOG_FILE keeps them.
    let log_file = std::env::var_os("HORSIE_LOG_FILE")
        .or_else(|| std::env::var_os("TI_LOG_FILE"))
        .and_then(|path| {
            std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
        });
    match log_file {
        Some(file) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init(),
        None => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime"),
    );

    let instance = horsie_core::resolve_instance_config();
    horsie_core::set_data_dir(instance.data_dir.clone());
    let data_dir = instance.data_dir;
    let window_title = instance.window_title;
    tracing::info!(
        data_dir = %data_dir.display(),
        window_title = %window_title,
        "starting Horsie instance"
    );
    // Held until the process exits; must come before anything touches the data dir.
    let _instance_lock = acquire_instance_lock_or_exit(&data_dir);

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
    let _pid_guard = match horsie_core::InstancePidGuard::acquire(&data_dir) {
        Ok(guard) => {
            tracing::debug!(
                pid = guard.pid(),
                pid_file = %guard.pid_path().display(),
                "recorded Horsie instance PID file"
            );
            Some(guard)
        }
        Err(err) => {
            tracing::warn!(
                data_dir = %data_dir.display(),
                error = %err,
                "failed to write Horsie instance PID file"
            );
            None
        }
    };
    let app_settings = AppSettings::load(&data_dir);
    let initial_theme = app_settings.theme.clone();
    let initial_global_hotkey = app_settings.global_hotkey;
    let initial_desktop_notifications = app_settings.desktop_notifications_enabled;
    let desktop_notifications_enabled = Arc::new(AtomicBool::new(initial_desktop_notifications));
    let (desktop_notif_tx, desktop_notif_rx) =
        futures::channel::mpsc::unbounded::<notifications::DesktopNotificationEvent>();
    let bind_override = resolve_bind_override();
    let mut initial_server_config = app_settings.server.clone();
    if initial_server_config.ensure_local_token() {
        let mut persisted = app_settings.clone();
        persisted.server = initial_server_config.clone();
        if let Err(err) = persisted.save(&data_dir) {
            tracing::warn!(error = %err, "failed to save the generated local server token");
        }
    }

    let providers = ProviderRegistry::new();

    let (state_changes_tx, _) = tokio::sync::broadcast::channel::<TiStateChange>(64);
    let server_settings =
        SettingsService::load(store.clone(), providers.clone(), state_changes_tx.clone());
    let _ = store
        .purge_expired_archived_sessions(server_settings.read(|s| s.archive_retention_days));

    // Built on the first Local-mode start only, so Remote mode never runs computer control.
    let local_engine: Arc<OnceLock<LocalEngine>> = Arc::new(OnceLock::new());
    let extension_names: Arc<OnceLock<Vec<String>>> = Arc::new(OnceLock::new());

    // Closure owned by main.rs to start the embedded in-process horsie-server on demand
    // (on boot in Local Mode, or if the user switches back from Remote Mode to Local Mode).
    // TiApp itself holds ZERO SessionStore / MetricsStore / McpManager / Agent handles!
    let local_server_starter = build_local_server_starter(
        runtime.clone(),
        data_dir.clone(),
        store.clone(),
        metrics.clone(),
        providers.clone(),
        local_engine.clone(),
        extension_names.clone(),
        state_changes_tx.clone(),
        server_settings.clone(),
        desktop_notifications_enabled.clone(),
        desktop_notif_tx.clone(),
    );

    // Start zero-TCP in-process embedded server in Local mode (default),
    // and optionally bind its TCP listener if upgraded with a fixed bind address,
    // remote access is enabled, or `--bind` / `HORSIE_BIND` / `TI_BIND` was passed.
    let local_server_handle: Arc<Mutex<Option<Arc<EmbeddedServerHandle>>>> =
        Arc::new(Mutex::new(None));
    let mut initial_server_error: Option<String> = None;
    let initial_client: Option<TiClient> = match initial_server_config.mode {
        ServerMode::Local => {
            let startup_bind =
                initial_server_config.startup_remote_bind_addr(bind_override.as_deref());
            let override_token = match &startup_bind {
                Ok(Some(addr))
                    if !addr.ip().is_loopback() && initial_server_config.local_token.is_none() =>
                {
                    Some(generate_local_token())
                }
                _ => None,
            };
            match (local_server_starter)(&initial_server_config, override_token) {
                Ok(handle) => {
                    let client = handle.client();
                    tracing::info!(
                        "started embedded horsie-server in-process (zero TCP for desktop)"
                    );
                    match startup_bind {
                        Ok(Some(bind_addr)) => {
                            if let Err(err) =
                                runtime.block_on(handle.start_remote_listener(bind_addr))
                            {
                                tracing::error!(
                                    addr = %bind_addr,
                                    error = %err,
                                    "failed to start remote TCP listener"
                                );
                                initial_server_error = Some(format!(
                                    "Failed to start remote listener on {bind_addr}: {err}"
                                ));
                            } else {
                                tracing::info!(addr = %bind_addr, "started remote TCP listener");
                            }
                        }
                        Ok(None) => {
                            tracing::info!(
                                "remote TCP listener disabled (Desktop-only zero-TCP mode)"
                            );
                        }
                        Err(err) => {
                            tracing::error!(error = %err, "invalid remote bind address configuration");
                            initial_server_error = Some(err.to_string());
                        }
                    }
                    *local_server_handle.lock().expect("local_server lock") = Some(handle);
                    Some(client)
                }
                Err(err) => {
                    tracing::error!(error = %err, "failed to start local embedded horsie-server");
                    initial_server_error = Some(format!("Failed to start local server: {err}"));
                    None
                }
            }
        }
        ServerMode::Remote => {
            let url = initial_server_config.remote_url.trim();
            if url.is_empty() {
                tracing::warn!("remote server mode selected with empty URL");
                None
            } else {
                match TiClient::new(url, initial_server_config.remote_token.clone()) {
                    Ok(c) => {
                        tracing::info!(url = %c.base_url(), "configured remote ti-server client");
                        Some(c)
                    }
                    Err(err) => {
                        tracing::warn!(url = %url, error = %err, "invalid remote ti-server URL");
                        None
                    }
                }
            }
        }
    };

    let engine_exit = local_engine.clone();
    let local_server_exit = local_server_handle.clone();
    let runtime_exit = runtime.clone();

    let app = gpui_kit::application().with_assets(TiAssets);
    app.on_reopen(|_cx| {
        system_tray::show_main_windows();
    });
    app.run(move |cx: &mut App| {
            gpui_kit::init(cx);
            let quit_engine = local_engine.clone();
            let quit_srv = local_server_handle.clone();
            let quit_rt = runtime.clone();
            cx.on_app_quit(move |_cx| {
                let mcp = quit_engine.get().map(|e| e.mcp_manager.clone());
                let srv = quit_srv.clone();
                let rt = quit_rt.clone();
                async move {
                    let handle = srv.lock().ok().and_then(|mut g| g.take());
                    let _ = rt
                        .spawn(async move {
                            if let Some(h) = handle {
                                let _ = h.stop_remote_listener().await;
                                h.state.graceful_shutdown().await;
                            }
                            if let Some(mcp) = mcp {
                                mcp.stop_all().await;
                            }
                        })
                        .await;
                }
            })
            .detach();
            // SIGTERM (e.g. from the deploy script) takes the normal quit path, so the server
            // shuts down gracefully. Not needed for correctness: in-flight bot wake-ups are
            // reconciled at the next start.
            #[cfg(unix)]
            {
                let (term_tx, term_rx) = futures::channel::oneshot::channel::<()>();
                runtime.spawn(async move {
                    use tokio::signal::unix::{SignalKind, signal};
                    if let Ok(mut sig) = signal(SignalKind::terminate()) {
                        sig.recv().await;
                        tracing::info!("SIGTERM received; quitting");
                        let _ = term_tx.send(());
                        // The handler replaced the default action: a second SIGTERM (the quit
                        // hung) exits right away, as SIGTERM would without it.
                        sig.recv().await;
                        tracing::warn!("second SIGTERM received; exiting now");
                        std::process::exit(143);
                    }
                });
                cx.spawn(async move |cx| {
                    if term_rx.await.is_ok() {
                        let _ = cx.update(|cx| {
                            system_tray::mark_allow_quit();
                            cx.quit();
                        });
                    }
                })
                .detach();
            }
            #[cfg(target_os = "macos")]
            set_macos_dock_icon();
            let tray_rx = system_tray::init_system_tray(
                TI_ICON_PNG,
                initial_global_hotkey,
                &window_title,
            );
            let notif_click_rx = notifications::init_desktop_notifications(cx);
            if initial_desktop_notifications {
                notifications::request_notification_authorization();
            }
            TiApp::register_keybindings(cx);
            TiApp::register_menus(cx);
        let mode = if initial_theme == "light" {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        Theme::change(mode, None, cx);
        #[cfg(target_os = "linux")]
        platform_ui::apply_linux_ui_font(cx);

        let bounds = Bounds::centered(None, size(px(1200.0), px(800.0)), cx);
        let data_dir = data_dir.clone();
        let window_title = window_title.clone();
        let runtime = runtime.clone();
        let extension_names = extension_names.clone();
        let initial_theme = initial_theme.clone();
        let initial_server_config = initial_server_config.clone();
        let initial_client = initial_client.clone();
        let initial_server_error = initial_server_error.clone();
        let local_server_handle = local_server_handle.clone();
        let local_server_starter = local_server_starter.clone();
        let state_changes_tx = state_changes_tx.clone();

        let mut tray_rx = Some(tray_rx);
        let mut desktop_notif_rx = Some(desktop_notif_rx);
        let mut notif_click_rx = Some(notif_click_rx);
        let desktop_notifications_enabled = desktop_notifications_enabled.clone();
        let mut window_options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..TitleBar::window_options()
        };
        #[cfg(target_os = "macos")]
        if let Some(titlebar) = window_options.titlebar.as_mut() {
            titlebar.traffic_light_position = Some(gpui::point(px(12.0), px(12.0)));
        }
        gpui_kit::open_window(
            window_options,
            cx,
            move |window, cx| {
                // The desktop smoke test (scripts/desktop-smoke.sh) waits for this line.
                tracing::info!("main window opened");
                #[cfg(target_os = "macos")]
                window.on_window_should_close(cx, |_window, _cx| {
                    if system_tray::allow_quit() {
                        return true;
                    }
                    system_tray::hide_main_windows();
                    false
                });
                // Linux/Windows: hide to the tray when one is showing, otherwise close (and
                // quit) as before (#HorsieDev/213).
                #[cfg(not(target_os = "macos"))]
                {
                    system_tray::register_main_window(window, cx);
                    window.on_window_should_close(cx, |_window, _cx| {
                        if system_tray::allow_quit() || !system_tray::tray_available() {
                            return true;
                        }
                        // Windows hides the window; Linux minimizes it (see system_tray).
                        tracing::info!("window close: hiding to the system tray");
                        system_tray::hide_main_windows();
                        false
                    });
                }

                let tray_rx = tray_rx
                    .take()
                    .expect("tray receiver should only be consumed once");
                let desktop_notif_rx = desktop_notif_rx
                    .take()
                    .expect("desktop notification receiver should only be consumed once");
                let notif_click_rx = notif_click_rx
                    .take()
                    .expect("notification click receiver should only be consumed once");
                cx.new(|cx| {
                    TiApp::new(
                        data_dir,
                        window_title,
                        runtime,
                        extension_names,
                        state_changes_tx,
                        initial_theme,
                        initial_global_hotkey,
                        desktop_notifications_enabled,
                        initial_server_config,
                        initial_client,
                        initial_server_error,
                        local_server_handle,
                        local_server_starter,
                        tray_rx,
                        desktop_notif_rx,
                        notif_click_rx,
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
        runtime_exit.block_on(async move {
            let _ = handle.stop_remote_listener().await;
            handle.state.graceful_shutdown().await;
        });
    }
    if let Some(engine) = engine_exit.get() {
        runtime_exit.block_on(engine.mcp_manager.stop_all());
    }
}

/// Starts Local mode's embedded in-process server with an optional explicit bearer token override.
pub type LocalServerStarter = Arc<
    dyn Fn(&ServerConnectionConfig, Option<String>) -> anyhow::Result<Arc<EmbeddedServerHandle>>
        + Send
        + Sync,
>;

#[allow(clippy::too_many_arguments)]
fn build_local_server_starter(
    runtime: Arc<tokio::runtime::Runtime>,
    data_dir: std::path::PathBuf,
    store: Arc<SessionStore>,
    metrics: Arc<dyn MetricsStore>,
    providers: Arc<ProviderRegistry>,
    local_engine: Arc<OnceLock<LocalEngine>>,
    extension_names: Arc<OnceLock<Vec<String>>>,
    state_changes_tx: tokio::sync::broadcast::Sender<TiStateChange>,
    server_settings: Arc<SettingsService>,
    desktop_notifications_enabled: Arc<AtomicBool>,
    desktop_notif_tx: futures::channel::mpsc::UnboundedSender<
        notifications::DesktopNotificationEvent,
    >,
) -> LocalServerStarter {
    Arc::new(
        move |server_config: &ServerConnectionConfig, explicit_token: Option<String>| {
            // The main/GPUI thread has no active Tokio context; ServerState::from_shared_components
            // and spawn_ti_state_bridge both call tokio::spawn.
            let _guard = runtime.enter();
            let engine = local_engine.get_or_init(|| {
                build_local_engine(
                    store.clone(),
                    metrics.clone(),
                    providers.clone(),
                    server_settings.clone(),
                    state_changes_tx.clone(),
                )
            });
            let _ = extension_names.set(engine.extensions.extension_names());
            let server_settings = server_settings.clone();
            let data_dir = data_dir.clone();
            let store = store.clone();
            let metrics = metrics.clone();
            let mcp_manager = engine.mcp_manager.clone();
            let providers = providers.clone();
            let extensions = engine.extensions.clone();
            let agent = engine.agent.clone();
            let admin_ctx = engine.admin_ctx.clone();
            let state_rx = state_changes_tx.subscribe();
            let hook_enabled = desktop_notifications_enabled.clone();
            let hook_tx = desktop_notif_tx.clone();
            let server_state = ServerState::from_shared_components(
                data_dir.clone(),
                store,
                metrics,
                mcp_manager,
                providers,
                extensions,
                agent,
                server_settings,
                true,
            );
            server_state
                .set_server_mode(horsie_server::server_control::ServerRunMode::DesktopLocal);
            server_state.bind_admin_context(&admin_ctx);
            server_state.spawn_ti_state_bridge(state_rx, false);
            server_state.notifications.set_local_hook(
                "desktop",
                Arc::new(move || hook_enabled.load(Ordering::Relaxed)),
                Arc::new(move |payload, severity| {
                    hook_tx
                        .unbounded_send(notifications::DesktopNotificationEvent {
                            payload,
                            severity,
                        })
                        .map_err(|_| "desktop notification receiver closed".to_string())
                }),
            );
            let token = explicit_token.or_else(|| {
                server_config
                    .local_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
            });
            start_embedded_server_with_state(server_state, &data_dir, token, false).map(Arc::new)
        },
    )
}

/// Desktop-only engine extensions. `computer_control` is macOS-only (#HorsieDev/211): on other
/// OSes every action would fail, so the tool isn't offered and `/health` reports it unavailable.
fn platform_extensions(store: &Arc<SessionStore>) -> Vec<Arc<dyn horsie_core::Extension>> {
    #[cfg(target_os = "macos")]
    return vec![Arc::new(ComputerControlExtension::new(store.clone()))];
    #[cfg(not(target_os = "macos"))]
    {
        let _ = store;
        tracing::info!("computer_control is macOS-only; not registering it on this OS");
        Vec::new()
    }
}

/// The in-process engine behind Local mode's embedded server.
struct LocalEngine {
    extensions: Arc<ExtensionHost>,
    agent: Arc<Agent>,
    mcp_manager: Arc<McpManager>,
    admin_ctx: Arc<TiAdminContext>,
}

fn build_local_engine(
    store: Arc<SessionStore>,
    metrics: Arc<dyn MetricsStore>,
    providers: Arc<ProviderRegistry>,
    server_settings: Arc<SettingsService>,
    state_changes_tx: tokio::sync::broadcast::Sender<TiStateChange>,
) -> LocalEngine {
    let admin_ctx = TiAdminContext::new(store.clone(), server_settings, state_changes_tx);
    let extensions = ExtensionHost::new(ToolRegistry::new(), providers);
    // macOS Screen Recording / Accessibility belong to this process, so only the desktop
    // app's own engine can offer computer control.
    register_engine_extensions(
        &extensions,
        store.clone(),
        metrics,
        admin_ctx.clone(),
        platform_extensions(&store),
    )
    .expect("failed to register engine extensions");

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
    // The desktop app keeps MCP secret values in the OS keyring (#HorsieDev/262).
    let mcp_manager = horsie_server::runtime::build_mcp_manager(store, true);
    agent.set_session_tool_provider(mcp_manager.clone());
    LocalEngine {
        extensions,
        agent,
        mcp_manager,
        admin_ctx,
    }
}

#[cfg(test)]
mod tests {
    use super::TiAssets;
    use gpui::AssetSource;
    use gpui_kit::component::{IconName, IconNamed};

    #[test]
    fn all_used_icon_names_resolve_in_ti_assets() {
        let icons = [
            IconName::ArrowLeft,
            IconName::ArrowUp,
            IconName::Bot,
            IconName::Calendar,
            IconName::Check,
            IconName::ChevronDown,
            IconName::ChevronRight,
            IconName::ChevronUp,
            IconName::CircleCheck,
            IconName::CircleX,
            IconName::Close,
            IconName::Copy,
            IconName::Delete,
            IconName::File,
            IconName::FileText,
            IconName::Folder,
            IconName::FolderOpen,
            IconName::Inbox,
            IconName::Info,
            IconName::LoaderCircle,
            IconName::Plus,
            IconName::Redo2,
            IconName::Search,
            IconName::Settings,
            IconName::Settings2,
            IconName::SquareTerminal,
            IconName::WindowClose,
            IconName::WindowMinimize,
            IconName::WindowRestore,
        ];

        for icon in icons {
            let path = icon.path();
            let loaded = TiAssets
                .load(path.as_ref())
                .unwrap_or_else(|e| panic!("failed to load icon ({path}): {e}"));
            let bytes = loaded
                .unwrap_or_else(|| panic!("icon ({path}) missing from TiAssets"));
            assert!(!bytes.is_empty(), "icon ({path}) resolved to empty bytes");
        }

        let extra_icons = [
            gpui_kit::assets::IconName::Image,
            gpui_kit::assets::IconName::ListTodo,
            gpui_kit::assets::IconName::MessageSquare,
            gpui_kit::assets::IconName::PanelLeftClose,
            gpui_kit::assets::IconName::PanelLeftOpen,
            gpui_kit::assets::IconName::PanelRightClose,
            gpui_kit::assets::IconName::PanelRightOpen,
            gpui_kit::assets::IconName::Pencil,
        ];
        for icon in extra_icons {
            let path = icon.path();
            let loaded = TiAssets
                .load(path.as_ref())
                .unwrap_or_else(|e| panic!("failed to load icon ({path}): {e}"));
            let bytes = loaded
                .unwrap_or_else(|| panic!("icon ({path}) missing from TiAssets"));
            assert!(!bytes.is_empty(), "icon ({path}) resolved to empty bytes");
        }

        for custom in ["icons/brain.svg", "icons/ti.svg"] {
            let bytes = TiAssets
                .load(custom)
                .unwrap_or_else(|e| panic!("failed to load custom asset {custom}: {e}"))
                .unwrap_or_else(|| panic!("custom asset {custom} missing from TiAssets"));
            assert!(!bytes.is_empty(), "custom asset {custom} resolved to empty bytes");
        }
    }

    #[test]
    fn local_server_starter_works_outside_tokio_runtime() {
        use super::*;

        let dir = std::env::temp_dir().join(format!(
            "horsie-local-server-starter-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime"),
        );
        let store = SessionStore::open(&dir).expect("open session store");
        let metrics: Arc<dyn MetricsStore> =
            SqliteMetricsStore::open_in_data_dir(&dir).expect("open metrics store");
        store.set_metrics_store(metrics.clone());
        let providers = ProviderRegistry::new();
        let (state_changes_tx, _) = tokio::sync::broadcast::channel::<TiStateChange>(16);
        let server_settings =
            SettingsService::load(store.clone(), providers.clone(), state_changes_tx.clone());
        let local_engine = Arc::new(OnceLock::new());
        let extension_names = Arc::new(OnceLock::new());
        let desktop_notifications_enabled = Arc::new(AtomicBool::new(false));
        let (desktop_notif_tx, _desktop_notif_rx) =
            futures::channel::mpsc::unbounded::<notifications::DesktopNotificationEvent>();

        let starter = build_local_server_starter(
            runtime.clone(),
            dir.clone(),
            store,
            metrics,
            providers,
            local_engine.clone(),
            extension_names,
            state_changes_tx,
            server_settings,
            desktop_notifications_enabled,
            desktop_notif_tx,
        );

        let config = ServerConnectionConfig::default();
        // Invoke from a plain OS thread with no active Tokio runtime context,
        // matching startup in main() and mode switching on the GPUI thread.
        let handle = std::thread::spawn(move || {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "test thread must not have an active Tokio runtime"
            );
            starter(&config, Some("test-local-token".to_string()))
        })
        .join()
        .expect("starter thread should not panic")
        .expect("local embedded server should start");

        runtime.block_on(async {
            handle
                .client()
                .health()
                .await
                .expect("in-process /api/v1/health should succeed");
            let _ = handle.stop_remote_listener().await;
            handle.state.graceful_shutdown().await;
            if let Some(engine) = local_engine.get() {
                engine.mcp_manager.stop_all().await;
            }
        });

        let _ = std::fs::remove_dir_all(&dir);
    }
}
