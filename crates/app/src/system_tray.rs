use futures::channel::mpsc as futures_mpsc;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

static ALLOW_QUIT: AtomicBool = AtomicBool::new(false);

pub fn allow_quit() -> bool {
    ALLOW_QUIT.load(Ordering::SeqCst)
}

pub fn mark_allow_quit() {
    ALLOW_QUIT.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    /// Linux: "Show" from the tray with the host's XDG activation token, which Wayland
    /// compositors (Mutter, KWin) require before they raise and focus the window.
    #[cfg(target_os = "linux")]
    ShowWindowWithActivationToken(String),
    OpenQuickSwitcher,
    NewSession,
    OpenSettings,
    Quit,
}

#[cfg(target_os = "windows")]
const SUPER_SHIFT_J: &str = "Win+Shift+J";
#[cfg(not(target_os = "windows"))]
const SUPER_SHIFT_J: &str = "Super+Shift+J";
// Super+Space / Win+Space switch input sources on GNOME and Windows, and the Shift variant
// switches back; Ctrl+Space toggles many input methods (IBus, Fcitx, Windows IMEs); Alt+Space
// opens the window menu. They stay selectable, labelled.
#[cfg(target_os = "windows")]
const SUPER_SHIFT_SPACE: &str = "Win+Shift+Space (may clash with input switching)";
#[cfg(not(target_os = "windows"))]
const SUPER_SHIFT_SPACE: &str = "Super+Shift+Space (may clash with input switching)";
#[cfg(target_os = "windows")]
const SUPER_SHIFT_SPACE_BADGE: &str = "Win+Shift+Space";
#[cfg(not(target_os = "windows"))]
const SUPER_SHIFT_SPACE_BADGE: &str = "Super+Shift+Space";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GlobalHotkeyPreset {
    #[default]
    CmdShiftJ,
    OptionSpace,
    CmdShiftSpace,
    CtrlSpace,
    Disabled,
}

impl GlobalHotkeyPreset {
    pub const ALL: [Self; 5] = [
        Self::CmdShiftJ,
        Self::OptionSpace,
        Self::CmdShiftSpace,
        Self::CtrlSpace,
        Self::Disabled,
    ];

    /// Off macOS, Cmd maps to Super (the Windows key) and Option to Alt, the keys
    /// `global-hotkey` registers. Super, not Ctrl: a global Ctrl+Shift+J would take the
    /// browsers' DevTools shortcut away from every app.
    pub fn display_label(self) -> &'static str {
        use crate::platform_ui::shortcut;
        match self {
            Self::CmdShiftJ => shortcut("⌘⇧J (Cmd+Shift+J)", SUPER_SHIFT_J),
            Self::OptionSpace => shortcut(
                "⌥Space (Option+Space)",
                "Alt+Space (clashes with the window menu)",
            ),
            Self::CmdShiftSpace => shortcut("⌘⇧Space (Cmd+Shift+Space)", SUPER_SHIFT_SPACE),
            Self::CtrlSpace => shortcut(
                "⌃Space (Ctrl+Space)",
                "Ctrl+Space (may clash with input methods)",
            ),
            Self::Disabled => "Disabled",
        }
    }

    pub fn short_badge(self) -> &'static str {
        use crate::platform_ui::shortcut;
        match self {
            Self::CmdShiftJ => shortcut("⌘⇧J", SUPER_SHIFT_J),
            Self::OptionSpace => shortcut("⌥Space", "Alt+Space"),
            Self::CmdShiftSpace => shortcut("⌘⇧Space", SUPER_SHIFT_SPACE_BADGE),
            Self::CtrlSpace => shortcut("⌃Space", "Ctrl+Space"),
            Self::Disabled => "Off",
        }
    }

    pub fn to_index(self) -> usize {
        Self::ALL.iter().position(|&p| p == self).unwrap_or(0)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{GlobalHotkeyPreset, TrayCommand};
    use futures::channel::mpsc as futures_mpsc;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AnyThread, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
        NSVariableStatusItemLength,
    };
    use objc2_foundation::{MainThreadMarker, NSData, NSObject, NSSize, NSString};
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::sync::OnceLock;

    // Carbon Event Manager FFI for system-wide global hotkeys (no Accessibility permission needed)
    const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
    const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
    const TI_HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"TIAG");
    const TI_HOTKEY_ID: u32 = 1;

    // Carbon modifier flags
    const CMD_KEY: u32 = 1 << 8; // 0x0100
    const SHIFT_KEY: u32 = 1 << 9; // 0x0200
    const OPTION_KEY: u32 = 1 << 11; // 0x0800
    const CONTROL_KEY: u32 = 1 << 12; // 0x1000

    // Carbon ANSI virtual key codes
    const K_VK_ANSI_J: u32 = 0x26; // 38
    const K_VK_SPACE: u32 = 0x31; // 49

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct EventTypeSpec {
        event_class: u32,
        event_kind: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct EventHotKeyID {
        signature: u32,
        id: u32,
    }

    type EventTargetRef = *mut c_void;
    type EventHandlerCallRef = *mut c_void;
    type EventRef = *mut c_void;
    type EventHandlerRef = *mut c_void;
    type EventHotKeyRef = *mut c_void;
    type OSStatus = i32;

    type EventHandlerUPP = unsafe extern "C" fn(
        in_handler_call_ref: EventHandlerCallRef,
        in_event: EventRef,
        in_user_data: *mut c_void,
    ) -> OSStatus;

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn GetApplicationEventTarget() -> EventTargetRef;
        fn InstallEventHandler(
            in_target: EventTargetRef,
            in_handler: EventHandlerUPP,
            in_num_types: u32,
            in_list: *const EventTypeSpec,
            in_user_data: *mut c_void,
            out_ref: *mut EventHandlerRef,
        ) -> OSStatus;
        fn RegisterEventHotKey(
            in_hot_key_code: u32,
            in_hot_key_modifiers: u32,
            in_hot_key_id: EventHotKeyID,
            in_target: EventTargetRef,
            in_options: u32,
            out_ref: *mut EventHotKeyRef,
        ) -> OSStatus;
        fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    }

    static TRAY_TX: OnceLock<futures_mpsc::UnboundedSender<TrayCommand>> = OnceLock::new();

    unsafe extern "C" fn hotkey_handler(
        _call_ref: EventHandlerCallRef,
        _event: EventRef,
        _user_data: *mut c_void,
    ) -> OSStatus {
        if let Some(tx) = TRAY_TX.get() {
            let _ = tx.unbounded_send(TrayCommand::OpenQuickSwitcher);
        }
        0 // noErr
    }

    struct TrayTargetIvars;

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TiTrayTarget"]
        #[ivars = TrayTargetIvars]
        struct TiTrayTarget;

        impl TiTrayTarget {
            #[unsafe(method(onShowWindow:))]
            fn on_show_window(&self, _sender: Option<&AnyObject>) {
                if let Some(tx) = TRAY_TX.get() {
                    let _ = tx.unbounded_send(TrayCommand::ShowWindow);
                }
            }

            #[unsafe(method(onQuickSwitcher:))]
            fn on_quick_switcher(&self, _sender: Option<&AnyObject>) {
                if let Some(tx) = TRAY_TX.get() {
                    let _ = tx.unbounded_send(TrayCommand::OpenQuickSwitcher);
                }
            }

            #[unsafe(method(onNewSession:))]
            fn on_new_session(&self, _sender: Option<&AnyObject>) {
                if let Some(tx) = TRAY_TX.get() {
                    let _ = tx.unbounded_send(TrayCommand::NewSession);
                }
            }

            #[unsafe(method(onOpenSettings:))]
            fn on_open_settings(&self, _sender: Option<&AnyObject>) {
                if let Some(tx) = TRAY_TX.get() {
                    let _ = tx.unbounded_send(TrayCommand::OpenSettings);
                }
            }

            #[unsafe(method(onQuit:))]
            fn on_quit(&self, _sender: Option<&AnyObject>) {
                if let Some(tx) = TRAY_TX.get() {
                    let _ = tx.unbounded_send(TrayCommand::Quit);
                }
            }
        }
    );

    impl TiTrayTarget {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(TrayTargetIvars);
            unsafe { msg_send![super(this), init] }
        }
    }

    struct TrayState {
        app_title: String,
        status_item: Retained<NSStatusItem>,
        status_menu_item: Retained<NSMenuItem>,
        quick_switcher_menu_item: Retained<NSMenuItem>,
        _target: Retained<TiTrayTarget>,
        _event_handler_ref: EventHandlerRef,
        hotkey_ref: EventHotKeyRef,
    }

    thread_local! {
        static TRAY_STATE: RefCell<Option<TrayState>> = const { RefCell::new(None) };
    }

    fn quick_switcher_menu_title(preset: GlobalHotkeyPreset) -> String {
        match preset {
            GlobalHotkeyPreset::Disabled => "Quick Switcher…".to_string(),
            other => format!("Quick Switcher… ({})", other.short_badge()),
        }
    }

    fn carbon_key_and_mods(preset: GlobalHotkeyPreset) -> Option<(u32, u32)> {
        match preset {
            GlobalHotkeyPreset::CmdShiftJ => Some((K_VK_ANSI_J, CMD_KEY | SHIFT_KEY)),
            GlobalHotkeyPreset::OptionSpace => Some((K_VK_SPACE, OPTION_KEY)),
            GlobalHotkeyPreset::CmdShiftSpace => Some((K_VK_SPACE, CMD_KEY | SHIFT_KEY)),
            GlobalHotkeyPreset::CtrlSpace => Some((K_VK_SPACE, CONTROL_KEY)),
            GlobalHotkeyPreset::Disabled => None,
        }
    }

    fn register_carbon_hotkey(preset: GlobalHotkeyPreset) -> EventHotKeyRef {
        let Some((key_code, modifiers)) = carbon_key_and_mods(preset) else {
            return std::ptr::null_mut();
        };
        let hotkey_id = EventHotKeyID {
            signature: TI_HOTKEY_SIGNATURE,
            id: TI_HOTKEY_ID,
        };
        let mut out_ref: EventHotKeyRef = std::ptr::null_mut();
        let status = unsafe {
            RegisterEventHotKey(
                key_code,
                modifiers,
                hotkey_id,
                GetApplicationEventTarget(),
                0,
                &mut out_ref,
            )
        };
        if status != 0 {
            tracing::warn!(
                ?preset,
                status,
                "failed to register global hotkey (may conflict with another app)"
            );
            return std::ptr::null_mut();
        }
        tracing::info!(?preset, "registered macOS global hotkey");
        out_ref
    }

    pub fn init(
        icon_png: &[u8],
        initial_hotkey: GlobalHotkeyPreset,
        app_title: &str,
    ) -> futures_mpsc::UnboundedReceiver<TrayCommand> {
        let (tx, rx) = futures_mpsc::unbounded();
        let _ = TRAY_TX.set(tx);

        let Some(mtm) = MainThreadMarker::new() else {
            tracing::warn!("system tray init skipped: not on main thread");
            return rx;
        };

        let status_bar = NSStatusBar::systemStatusBar();
        let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);

        if let Some(button) = status_item.button(mtm) {
            let data = NSData::with_bytes(icon_png);
            if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
                image.setSize(NSSize::new(18.0, 18.0));
                button.setImage(Some(&image));
            } else {
                button.setTitle(&NSString::from_str("J"));
            }
            button.setToolTip(Some(&NSString::from_str(app_title)));
        }

        let target = TiTrayTarget::new(mtm);
        let menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(app_title));
        menu.setAutoenablesItems(false);

        let idle_title = format!("{app_title} — Idle");
        let status_menu_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(&idle_title),
                None,
                &NSString::from_str(""),
            )
        };
        status_menu_item.setEnabled(false);
        menu.addItem(&status_menu_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let make_item = |title: &str, action: objc2::runtime::Sel| -> Retained<NSMenuItem> {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(""),
                )
            };
            unsafe {
                let target_obj: &AnyObject = &*target;
                item.setTarget(Some(target_obj));
            }
            item.setEnabled(true);
            item
        };

        let show_item = make_item(&format!("Show {app_title}"), sel!(onShowWindow:));
        let quick_switcher_menu_item = make_item(
            &quick_switcher_menu_title(initial_hotkey),
            sel!(onQuickSwitcher:),
        );
        let new_session_item = make_item("New Session", sel!(onNewSession:));
        let settings_item = make_item("Settings…", sel!(onOpenSettings:));
        let quit_item = make_item(&format!("Quit {app_title}"), sel!(onQuit:));

        menu.addItem(&show_item);
        menu.addItem(&quick_switcher_menu_item);
        menu.addItem(&new_session_item);
        menu.addItem(&settings_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&quit_item);

        status_item.setMenu(Some(&menu));

        // Install Carbon global hotkey handler
        let event_spec = EventTypeSpec {
            event_class: K_EVENT_CLASS_KEYBOARD,
            event_kind: K_EVENT_HOT_KEY_PRESSED,
        };
        let mut event_handler_ref: EventHandlerRef = std::ptr::null_mut();
        let handler_status = unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                hotkey_handler,
                1,
                &event_spec,
                std::ptr::null_mut(),
                &mut event_handler_ref,
            )
        };
        let hotkey_ref = if handler_status == 0 {
            register_carbon_hotkey(initial_hotkey)
        } else {
            tracing::warn!(handler_status, "failed to install Carbon hotkey handler");
            std::ptr::null_mut()
        };

        TRAY_STATE.with(|slot| {
            *slot.borrow_mut() = Some(TrayState {
                app_title: app_title.to_string(),
                status_item,
                status_menu_item,
                quick_switcher_menu_item,
                _target: target,
                _event_handler_ref: event_handler_ref,
                hotkey_ref,
            });
        });

        rx
    }

    pub fn update_running_sessions(running_count: usize) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        TRAY_STATE.with(|slot| {
            let borrow = slot.borrow();
            let Some(state) = borrow.as_ref() else {
                return;
            };
            let status_text = match running_count {
                0 => format!("{} — Idle", state.app_title),
                1 => format!("{} — 1 session running", state.app_title),
                n => format!("{} — {n} sessions running", state.app_title),
            };
            state
                .status_menu_item
                .setTitle(&NSString::from_str(&status_text));

            if let Some(button) = state.status_item.button(mtm) {
                let badge = if running_count > 0 {
                    format!(" {running_count}")
                } else {
                    String::new()
                };
                button.setTitle(&NSString::from_str(&badge));
            }
        });
    }

    pub fn update_global_hotkey(preset: GlobalHotkeyPreset) {
        TRAY_STATE.with(|slot| {
            let mut borrow = slot.borrow_mut();
            let Some(state) = borrow.as_mut() else {
                return;
            };
            if !state.hotkey_ref.is_null() {
                unsafe {
                    let _ = UnregisterEventHotKey(state.hotkey_ref);
                }
                state.hotkey_ref = std::ptr::null_mut();
            }
            state.hotkey_ref = register_carbon_hotkey(preset);
            state
                .quick_switcher_menu_item
                .setTitle(&NSString::from_str(&quick_switcher_menu_title(preset)));
        });
    }

    unsafe extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    fn defer_to_main_queue(work: unsafe extern "C" fn(*mut c_void)) {
        unsafe {
            dispatch_async_f(
                &_dispatch_main_q as *const c_void,
                std::ptr::null_mut(),
                work,
            );
        }
    }

    unsafe extern "C" fn hide_main_windows_now(_ctx: *mut c_void) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        for window in app.windows() {
            if window.level() == 0 && window.canBecomeKeyWindow() {
                window.orderOut(None);
            }
        }
    }

    unsafe extern "C" fn show_main_windows_now(_ctx: *mut c_void) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        app.unhide(None);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        for window in app.windows() {
            if window.level() == 0 && window.canBecomeKeyWindow() {
                window.deminiaturize(None);
                window.makeKeyAndOrderFront(None);
            }
        }
    }

    unsafe extern "C" fn activate_app_only_now(_ctx: *mut c_void) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }

    pub fn hide_main_windows() {
        defer_to_main_queue(hide_main_windows_now);
    }

    pub fn show_main_windows() {
        defer_to_main_queue(show_main_windows_now);
    }

    pub fn activate_app_only() {
        defer_to_main_queue(activate_app_only_now);
    }
}

/// Linux and Windows (#HorsieDev/213): the tray backends below, a global hotkey through
/// `global-hotkey`, and window hide/show deferred onto GPUI's main thread (as macOS defers to
/// the main dispatch queue), so they are safe to call from inside an update.
#[cfg(not(target_os = "macos"))]
mod desktop {
    use super::{GlobalHotkeyPreset, TrayCommand};
    use futures::channel::mpsc as futures_mpsc;
    use gpui::{AnyWindowHandle, App, AppContext as _, AsyncApp, Window};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};

    static TRAY_TX: OnceLock<futures_mpsc::UnboundedSender<TrayCommand>> = OnceLock::new();
    /// Whether a tray icon is showing; closing the window hides it only then.
    static TRAY_AVAILABLE: AtomicBool = AtomicBool::new(false);
    /// Why the global hotkey can't work here, shown under the setting.
    static HOTKEY_NOTE: Mutex<Option<&'static str>> = Mutex::new(None);

    thread_local! {
        static MAIN_WINDOW: RefCell<Option<(AsyncApp, AnyWindowHandle)>> =
            const { RefCell::new(None) };
    }

    pub(super) fn send(cmd: TrayCommand) {
        if let Some(tx) = TRAY_TX.get() {
            let _ = tx.unbounded_send(cmd);
        }
    }

    pub(super) fn set_tray_available(available: bool) {
        TRAY_AVAILABLE.store(available, Ordering::SeqCst);
    }

    pub fn tray_available() -> bool {
        TRAY_AVAILABLE.load(Ordering::SeqCst)
    }

    pub(super) fn set_hotkey_note(note: Option<&'static str>) {
        if let Ok(mut slot) = HOTKEY_NOTE.lock() {
            *slot = note;
        }
    }

    pub fn global_hotkey_unsupported_reason() -> Option<&'static str> {
        HOTKEY_NOTE.lock().ok().and_then(|slot| *slot)
    }

    pub(super) fn status_text(app_title: &str, running_count: usize) -> String {
        match running_count {
            0 => format!("{app_title} — Idle"),
            1 => format!("{app_title} — 1 session running"),
            n => format!("{app_title} — {n} sessions running"),
        }
    }

    pub(super) fn quick_switcher_menu_title(preset: GlobalHotkeyPreset) -> String {
        match preset {
            GlobalHotkeyPreset::Disabled => "Quick Switcher…".to_string(),
            other => format!("Quick Switcher… ({})", other.short_badge()),
        }
    }

    pub fn init(
        icon_png: &[u8],
        initial_hotkey: GlobalHotkeyPreset,
        app_title: &str,
    ) -> futures_mpsc::UnboundedReceiver<TrayCommand> {
        let (tx, rx) = futures_mpsc::unbounded();
        let _ = TRAY_TX.set(tx);
        #[cfg(target_os = "linux")]
        super::linux_tray::start(icon_png, initial_hotkey, app_title);
        #[cfg(target_os = "windows")]
        super::windows_tray::start(icon_png, initial_hotkey, app_title);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (icon_png, app_title);
            tracing::info!("tray init: no tray host (unsupported OS); closing the window quits");
        }
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        super::hotkey::init(initial_hotkey);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = initial_hotkey;
        rx
    }

    /// Remembers the main window so tray commands can hide and show it.
    pub fn register_main_window(window: &Window, cx: &App) {
        let entry = (cx.to_async(), window.window_handle());
        MAIN_WINDOW.with(|slot| *slot.borrow_mut() = Some(entry));
    }

    /// Runs `f` on the main window once the current update (if any) has finished.
    fn defer_with_main_window(f: impl FnOnce(&mut Window) + 'static) {
        let Some((cx, handle)) = MAIN_WINDOW.with(|slot| slot.borrow().clone()) else {
            return;
        };
        cx.spawn(async move |cx: &mut AsyncApp| {
            let _ = cx.update_window(handle, |_, window, _| f(window));
        })
        .detach();
    }

    pub fn update_running_sessions(running_count: usize) {
        #[cfg(target_os = "linux")]
        super::linux_tray::update_running_sessions(running_count);
        #[cfg(target_os = "windows")]
        super::windows_tray::update_running_sessions(running_count);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = running_count;
    }

    pub fn update_global_hotkey(preset: GlobalHotkeyPreset) {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        super::hotkey::update(preset);
        #[cfg(target_os = "linux")]
        super::linux_tray::update_global_hotkey(preset);
        #[cfg(target_os = "windows")]
        super::windows_tray::update_global_hotkey(preset);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = preset;
    }

    /// Windows hides the window (it stays reachable from the tray). `ShowWindow` and
    /// `SetForegroundWindow` deliver window messages synchronously, which re-enter GPUI's window
    /// procedure, so they run outside `update_window` (inside it the App is already borrowed).
    #[cfg(target_os = "windows")]
    pub fn hide_main_windows() {
        let Some((cx, handle)) = MAIN_WINDOW.with(|slot| slot.borrow().clone()) else {
            return;
        };
        cx.spawn(async move |cx: &mut AsyncApp| {
            let hwnd = cx
                .update_window(handle, |_, window, _| super::windows_tray::hwnd(window))
                .ok()
                .flatten();
            if let Some(hwnd) = hwnd {
                super::windows_tray::hide_hwnd(hwnd);
            }
        })
        .detach();
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    pub fn hide_main_windows() {
        defer_with_main_window(|window| window.minimize_window());
    }

    /// Linux minimizes the window, as GPUI has no unmap there. Compositors that don't minimize
    /// (sway, Hyprland, i3, …) would leave a close that does nothing, so the app quits instead:
    /// right away when the compositor says it can't minimize (xdg-shell `wm_capabilities`),
    /// or when the window still has focus shortly after the request.
    #[cfg(target_os = "linux")]
    pub fn hide_main_windows() {
        let Some((cx, handle)) = MAIN_WINDOW.with(|slot| slot.borrow().clone()) else {
            return;
        };
        cx.spawn(async move |cx: &mut AsyncApp| {
            let minimizing = cx
                .update_window(handle, |_, window, _| {
                    let can_minimize = window.window_controls().minimize;
                    if can_minimize {
                        window.minimize_window();
                    }
                    can_minimize
                })
                .unwrap_or(false);
            if minimizing {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(750))
                    .await;
                let still_focused = cx
                    .update_window(handle, |_, window, _| window.is_window_active())
                    .unwrap_or(false);
                if !still_focused {
                    return;
                }
                tracing::info!("window close: the compositor ignored minimize; quitting");
            } else {
                tracing::info!("window close: the compositor can't minimize windows; quitting");
            }
            send(TrayCommand::Quit);
        })
        .detach();
    }

    #[cfg(not(target_os = "windows"))]
    pub fn show_main_windows() {
        defer_with_main_window(|window| window.activate_window());
    }

    /// See [`hide_main_windows`]: the Win32 calls run outside the App borrow.
    #[cfg(target_os = "windows")]
    pub fn show_main_windows() {
        let Some((cx, handle)) = MAIN_WINDOW.with(|slot| slot.borrow().clone()) else {
            return;
        };
        cx.spawn(async move |cx: &mut AsyncApp| {
            let hwnd = cx
                .update_window(handle, |_, window, _| super::windows_tray::hwnd(window))
                .ok()
                .flatten();
            if let Some(hwnd) = hwnd {
                super::windows_tray::show_hwnd(hwnd);
            }
            let _ = cx.update_window(handle, |_, window, _| window.activate_window());
        })
        .detach();
    }

    /// Wayland only raises and focuses a window for a valid XDG activation token (GPUI's own
    /// `activate` has no input serial to get one from a tray click). Falls back to the
    /// plain activation on X11 or when the token can't be used.
    #[cfg(target_os = "linux")]
    pub fn show_main_windows_with_activation_token(token: String) {
        defer_with_main_window(move |window| {
            if let Err(err) = super::wayland_activation::activate(window, &token) {
                tracing::debug!(reason = %err, "activation token not used");
                window.activate_window();
            }
        });
    }

    /// macOS-only concept (activate without raising windows); nothing to do here.
    pub fn activate_app_only() {}

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn tray_status_and_quick_switcher_titles() {
            assert_eq!(status_text("Horsie", 0), "Horsie — Idle");
            assert_eq!(status_text("Horsie", 1), "Horsie — 1 session running");
            assert_eq!(status_text("Horsie", 3), "Horsie — 3 sessions running");
            assert_eq!(
                quick_switcher_menu_title(GlobalHotkeyPreset::CmdShiftJ),
                format!("Quick Switcher… ({})", super::super::SUPER_SHIFT_J)
            );
            assert_eq!(
                quick_switcher_menu_title(GlobalHotkeyPreset::Disabled),
                "Quick Switcher…"
            );
        }
    }
}

/// Global quick-switcher hotkey on X11 and Windows via `global-hotkey` (macOS uses Carbon
/// above). Wayland has no global key grabs (that needs the GlobalShortcuts portal), so it is
/// marked unsupported there.
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod hotkey {
    use super::desktop::{send, set_hotkey_note};
    use super::{GlobalHotkeyPreset, TrayCommand};
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    use std::cell::RefCell;

    pub(super) const WAYLAND_NOTE: &str = "Global hotkeys aren't supported on Wayland yet; \
         use Jump… in the title bar or the tray menu.";

    struct State {
        manager: GlobalHotKeyManager,
        registered: Option<HotKey>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    /// Cmd maps to Super and Option to Alt, matching the labels off macOS.
    pub(super) fn hotkey_for(preset: GlobalHotkeyPreset) -> Option<HotKey> {
        // META is the Super/Windows key (`SUPER` is the deprecated alias).
        let super_shift = Modifiers::META | Modifiers::SHIFT;
        match preset {
            GlobalHotkeyPreset::CmdShiftJ => Some(HotKey::new(Some(super_shift), Code::KeyJ)),
            GlobalHotkeyPreset::OptionSpace => Some(HotKey::new(Some(Modifiers::ALT), Code::Space)),
            GlobalHotkeyPreset::CmdShiftSpace => Some(HotKey::new(Some(super_shift), Code::Space)),
            GlobalHotkeyPreset::CtrlSpace => {
                Some(HotKey::new(Some(Modifiers::CONTROL), Code::Space))
            }
            GlobalHotkeyPreset::Disabled => None,
        }
    }

    /// A Wayland session: `XDG_SESSION_TYPE=wayland` or a `WAYLAND_DISPLAY`. GPUI then runs
    /// as a native Wayland client, and `global-hotkey`'s X11 grabs (through XWayland, if any)
    /// would only see keys typed into other X11 windows.
    pub(super) fn is_wayland_session(
        xdg_session_type: Option<&str>,
        wayland_display: Option<&str>,
    ) -> bool {
        xdg_session_type.is_some_and(|t| t.eq_ignore_ascii_case("wayland"))
            || wayland_display.is_some_and(|d| !d.is_empty())
    }

    pub fn init(preset: GlobalHotkeyPreset) {
        if cfg!(target_os = "linux") {
            let session = std::env::var("XDG_SESSION_TYPE").ok();
            let display = std::env::var("WAYLAND_DISPLAY").ok();
            if is_wayland_session(session.as_deref(), display.as_deref()) {
                set_hotkey_note(Some(WAYLAND_NOTE));
                tracing::info!("global hotkey: unsupported on Wayland");
                return;
            }
        }
        let manager = match GlobalHotKeyManager::new() {
            Ok(manager) => manager,
            Err(err) => {
                set_hotkey_note(Some(
                    "The global hotkey could not be set up on this system.",
                ));
                tracing::warn!(error = %err, "global hotkey: manager failed to start");
                return;
            }
        };
        GlobalHotKeyEvent::set_event_handler(Some(|event: GlobalHotKeyEvent| {
            if event.state() == HotKeyState::Pressed {
                send(TrayCommand::OpenQuickSwitcher);
            }
        }));
        STATE.with(|slot| {
            *slot.borrow_mut() = Some(State {
                manager,
                registered: None,
            })
        });
        update(preset);
    }

    pub fn update(preset: GlobalHotkeyPreset) {
        STATE.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(state) = slot.as_mut() else {
                return;
            };
            if let Some(old) = state.registered.take() {
                let _ = state.manager.unregister(old);
            }
            set_hotkey_note(None);
            let Some(hotkey) = hotkey_for(preset) else {
                return;
            };
            match state.manager.register(hotkey) {
                Ok(()) => {
                    state.registered = Some(hotkey);
                    tracing::info!(?preset, "registered global hotkey");
                }
                Err(err) => {
                    set_hotkey_note(Some(
                        "This hotkey couldn't be registered; another app or the system may \
                         be using it. Pick a different one.",
                    ));
                    tracing::warn!(
                        ?preset,
                        error = %err,
                        "failed to register global hotkey (may conflict with another app)"
                    )
                }
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn presets_map_cmd_to_super_and_option_to_alt() {
            let super_shift = Modifiers::META | Modifiers::SHIFT;
            assert_eq!(
                hotkey_for(GlobalHotkeyPreset::CmdShiftJ),
                Some(HotKey::new(Some(super_shift), Code::KeyJ))
            );
            assert_eq!(
                hotkey_for(GlobalHotkeyPreset::CmdShiftSpace),
                Some(HotKey::new(Some(super_shift), Code::Space))
            );
            assert_eq!(
                hotkey_for(GlobalHotkeyPreset::OptionSpace),
                Some(HotKey::new(Some(Modifiers::ALT), Code::Space))
            );
            assert_eq!(
                hotkey_for(GlobalHotkeyPreset::CtrlSpace),
                Some(HotKey::new(Some(Modifiers::CONTROL), Code::Space))
            );
            assert_eq!(hotkey_for(GlobalHotkeyPreset::Disabled), None);
        }

        #[test]
        fn wayland_session_detection() {
            assert!(is_wayland_session(Some("wayland"), None));
            assert!(is_wayland_session(Some("x11"), Some("wayland-0")));
            assert!(!is_wayland_session(Some("x11"), None));
            assert!(!is_wayland_session(None, Some("")));
            assert!(!is_wayland_session(None, None));
        }
    }
}

/// The tray icon image off macOS: the app icon decoded and box-filtered to tray size.
#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod icon_image {
    /// RGBA8 pixels of `png_bytes`, scaled to `size`×`size`.
    pub fn tray_icon_rgba(png_bytes: &[u8], size: u32) -> Option<Vec<u8>> {
        let (width, height, rgba) = decode_png_rgba(png_bytes)?;
        Some(downscale_rgba(&rgba, width, height, size))
    }

    fn decode_png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.set_transformations(
            png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
        );
        let mut reader = decoder.read_info().ok()?;
        let mut buf = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut buf).ok()?;
        buf.truncate(info.buffer_size());
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::GrayscaleAlpha => buf
                .chunks_exact(2)
                .flat_map(|p| [p[0], p[0], p[0], p[1]])
                .collect(),
            _ => return None,
        };
        Some((info.width, info.height, rgba))
    }

    /// Area average with alpha weighting, so transparent pixels don't darken the edges.
    fn downscale_rgba(src: &[u8], width: u32, height: u32, size: u32) -> Vec<u8> {
        let mut out = vec![0u8; (size * size * 4) as usize];
        if width == 0 || height == 0 || size == 0 {
            return out;
        }
        for oy in 0..size {
            let y0 = oy * height / size;
            let y1 = ((oy + 1) * height / size).max(y0 + 1).min(height);
            for ox in 0..size {
                let x0 = ox * width / size;
                let x1 = ((ox + 1) * width / size).max(x0 + 1).min(width);
                let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
                for y in y0..y1 {
                    for x in x0..x1 {
                        let i = ((y * width + x) * 4) as usize;
                        let pa = u64::from(src[i + 3]);
                        r += u64::from(src[i]) * pa;
                        g += u64::from(src[i + 1]) * pa;
                        b += u64::from(src[i + 2]) * pa;
                        a += pa;
                        n += 1;
                    }
                }
                let o = ((oy * size + ox) * 4) as usize;
                if a > 0 {
                    out[o] = (r / a) as u8;
                    out[o + 1] = (g / a) as u8;
                    out[o + 2] = (b / a) as u8;
                }
                out[o + 3] = (a / n.max(1)) as u8;
            }
        }
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn app_icon_decodes_and_scales_to_tray_size() {
            let png = include_bytes!("../assets/AppIcon.png");
            let icon = tray_icon_rgba(png, 32).expect("app icon decodes");
            assert_eq!(icon.len(), 32 * 32 * 4);
            assert!(icon.chunks_exact(4).any(|p| p[3] > 0), "icon is not blank");
            assert!(tray_icon_rgba(b"not a png", 32).is_none());
        }

        #[test]
        fn downscale_averages_and_keeps_transparent_pixels_transparent() {
            // 2×2: three opaque red pixels and one transparent black one → one pixel.
            let src = [
                255, 0, 0, 255, 255, 0, 0, 255, //
                255, 0, 0, 255, 0, 0, 0, 0,
            ];
            assert_eq!(downscale_rgba(&src, 2, 2, 1), vec![255, 0, 0, 191]);
            assert_eq!(downscale_rgba(&[0, 0, 0, 0], 1, 1, 2), vec![0; 16]);
        }
    }
}

/// Linux tray: a StatusNotifierItem (KDE, GNOME with the AppIndicator extension, XFCE, …)
/// served over D-Bus by `ksni` on its own thread and tokio runtime. No GTK main loop is needed
/// next to GPUI's. Without a tray host the item waits for one, and closing the window quits.
#[cfg(target_os = "linux")]
mod linux_tray {
    use super::desktop::{quick_switcher_menu_title, send, set_tray_available, status_text};
    use super::{GlobalHotkeyPreset, TrayCommand};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;

    enum Update {
        Running(usize),
        Hotkey(GlobalHotkeyPreset),
    }

    static UPDATES: OnceLock<mpsc::UnboundedSender<Update>> = OnceLock::new();
    /// Whether a StatusNotifierWatcher/Host is up, as last reported by `ksni`.
    static SNI_UP: AtomicBool = AtomicBool::new(true);

    struct HorsieTray {
        app_title: String,
        running: usize,
        hotkey: GlobalHotkeyPreset,
        icon: Vec<ksni::Icon>,
    }

    fn menu_item(label: String, cmd: TrayCommand) -> ksni::MenuItem<HorsieTray> {
        ksni::menu::StandardItem {
            label,
            activate: Box::new(move |_: &mut HorsieTray, token| match cmd {
                TrayCommand::ShowWindow => send(show_command(token)),
                _ => send(cmd.clone()),
            }),
            ..Default::default()
        }
        .into()
    }

    /// "Show" carries the host's XDG activation token when it sent one (Wayland hosts do).
    pub(super) fn show_command(xdg_token: Option<String>) -> TrayCommand {
        match xdg_token.filter(|t| !t.is_empty()) {
            Some(token) => TrayCommand::ShowWindowWithActivationToken(token),
            None => TrayCommand::ShowWindow,
        }
    }

    impl ksni::Tray for HorsieTray {
        fn id(&self) -> String {
            "horsie".into()
        }

        fn title(&self) -> String {
            self.app_title.clone()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.icon.clone()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: status_text(&self.app_title, self.running),
                ..Default::default()
            }
        }

        /// The running-sessions badge, shown next to the icon by AppIndicator hosts.
        fn x_ayatana_label(&self) -> String {
            if self.running > 0 {
                self.running.to_string()
            } else {
                String::new()
            }
        }

        fn x_ayatana_label_guide(&self) -> String {
            "99".into()
        }

        fn activate(&mut self, _x: i32, _y: i32, xdg_token: Option<String>) {
            send(show_command(xdg_token));
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            vec![
                ksni::menu::StandardItem {
                    label: status_text(&self.app_title, self.running),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                ksni::MenuItem::Separator,
                menu_item(format!("Show {}", self.app_title), TrayCommand::ShowWindow),
                menu_item(
                    quick_switcher_menu_title(self.hotkey),
                    TrayCommand::OpenQuickSwitcher,
                ),
                menu_item("New Session".into(), TrayCommand::NewSession),
                menu_item("Settings…".into(), TrayCommand::OpenSettings),
                ksni::MenuItem::Separator,
                menu_item(format!("Quit {}", self.app_title), TrayCommand::Quit),
            ]
        }

        fn tray_unavailable(&self, reason: ksni::Error) -> bool {
            SNI_UP.store(false, Ordering::SeqCst);
            set_tray_available(false);
            tracing::info!(%reason, "system tray host unavailable; closing the window quits");
            true // keep the service and wait for a host
        }

        fn tray_available(&self) {
            SNI_UP.store(true, Ordering::SeqCst);
            set_tray_available(true);
            tracing::info!("system tray host available");
        }
    }

    /// ARGB32 in network byte order, as StatusNotifierItem pixmaps want it.
    fn argb_icon(size: u32, rgba: &[u8]) -> ksni::Icon {
        let data = rgba
            .chunks_exact(4)
            .flat_map(|p| [p[3], p[0], p[1], p[2]])
            .collect();
        ksni::Icon {
            width: size as i32,
            height: size as i32,
            data,
        }
    }

    pub fn start(icon_png: &[u8], hotkey: GlobalHotkeyPreset, app_title: &str) {
        let icon = [32u32, 64]
            .into_iter()
            .filter_map(|size| {
                super::icon_image::tray_icon_rgba(icon_png, size).map(|rgba| argb_icon(size, &rgba))
            })
            .collect();
        let tray = HorsieTray {
            app_title: app_title.to_string(),
            running: 0,
            hotkey,
            icon,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = UPDATES.set(tx);
        let spawned = std::thread::Builder::new()
            .name("horsie-tray".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(run(tray, rx)),
                    Err(err) => tracing::warn!(
                        error = %err,
                        "tray init: no tray host (runtime failed); closing the window quits"
                    ),
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(
                error = %err,
                "tray init: no tray host (thread failed); closing the window quits"
            );
        }
    }

    async fn run(tray: HorsieTray, mut updates: mpsc::UnboundedReceiver<Update>) {
        use ksni::TrayMethods as _;
        // Keep waiting when the desktop's tray isn't up yet (or never is); `ksni` reports that
        // through `tray_unavailable` before `spawn` returns. Only a missing D-Bus fails here.
        let handle = match tray.assume_sni_available(true).spawn().await {
            Ok(handle) => handle,
            Err(err) => {
                set_tray_available(false);
                tracing::info!(
                    reason = %err,
                    "tray init: no tray host; closing the window quits"
                );
                return;
            }
        };
        if SNI_UP.load(Ordering::SeqCst) {
            set_tray_available(true);
            tracing::info!("tray init: ok (StatusNotifierItem)");
        } else {
            tracing::info!(
                "tray init: no tray host yet; closing the window quits until one appears"
            );
        }
        while let Some(update) = updates.recv().await {
            handle
                .update(|tray| match update {
                    Update::Running(n) => tray.running = n,
                    Update::Hotkey(preset) => tray.hotkey = preset,
                })
                .await;
        }
    }

    pub fn update_running_sessions(running_count: usize) {
        if let Some(tx) = UPDATES.get() {
            let _ = tx.send(Update::Running(running_count));
        }
    }

    pub fn update_global_hotkey(preset: GlobalHotkeyPreset) {
        if let Some(tx) = UPDATES.get() {
            let _ = tx.send(Update::Hotkey(preset));
        }
    }
}

/// Windows tray: `Shell_NotifyIcon` through `tray-icon`, created on GPUI's main thread, whose
/// message loop drives it. Left click shows the window, right click opens the menu.
#[cfg(target_os = "windows")]
mod windows_tray {
    use super::desktop::{quick_switcher_menu_title, send, set_tray_available, status_text};
    use super::{GlobalHotkeyPreset, TrayCommand};
    use gpui::Window;
    use std::cell::RefCell;
    use std::sync::Arc;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    struct State {
        app_title: String,
        tray: TrayIcon,
        status_item: MenuItem,
        quick_switcher_item: MenuItem,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    const SHOW: &str = "horsie.show";
    const QUICK_SWITCHER: &str = "horsie.quick_switcher";
    const NEW_SESSION: &str = "horsie.new_session";
    const SETTINGS: &str = "horsie.settings";
    const QUIT: &str = "horsie.quit";

    pub fn start(icon_png: &[u8], hotkey: GlobalHotkeyPreset, app_title: &str) {
        let menu = Menu::new();
        let status_item = MenuItem::new(status_text(app_title, 0), false, None);
        let quick_switcher_item = MenuItem::with_id(
            QUICK_SWITCHER,
            quick_switcher_menu_title(hotkey),
            true,
            None,
        );
        let appended = menu.append_items(&[
            &status_item,
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(SHOW, format!("Show {app_title}"), true, None),
            &quick_switcher_item,
            &MenuItem::with_id(NEW_SESSION, "New Session", true, None),
            &MenuItem::with_id(SETTINGS, "Settings…", true, None),
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(QUIT, format!("Quit {app_title}"), true, None),
        ]);
        if let Err(err) = appended {
            tracing::warn!(error = %err, "tray menu items failed to append");
        }
        MenuEvent::set_event_handler(Some(Arc::new(|event: MenuEvent| {
            let cmd = match event.id.0.as_str() {
                SHOW => TrayCommand::ShowWindow,
                QUICK_SWITCHER => TrayCommand::OpenQuickSwitcher,
                NEW_SESSION => TrayCommand::NewSession,
                SETTINGS => TrayCommand::OpenSettings,
                QUIT => TrayCommand::Quit,
                _ => return,
            };
            send(cmd);
        })));
        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                send(TrayCommand::ShowWindow);
            }
        }));

        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(status_text(app_title, 0))
            .with_menu_on_left_click(false);
        if let Some(icon) = super::icon_image::tray_icon_rgba(icon_png, 32)
            .and_then(|rgba| Icon::from_rgba(rgba, 32, 32).ok())
        {
            builder = builder.with_icon(icon);
        }
        match builder.build() {
            Ok(tray) => {
                set_tray_available(true);
                tracing::info!("tray init: ok (Shell_NotifyIcon)");
                STATE.with(|slot| {
                    *slot.borrow_mut() = Some(State {
                        app_title: app_title.to_string(),
                        tray,
                        status_item,
                        quick_switcher_item,
                    })
                });
            }
            Err(err) => tracing::info!(
                reason = %err,
                "tray init: no tray host; closing the window quits"
            ),
        }
    }

    pub fn update_running_sessions(running_count: usize) {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow().as_ref() {
                let text = status_text(&state.app_title, running_count);
                state.status_item.set_text(&text);
                let _ = state.tray.set_tooltip(Some(&text));
            }
        });
    }

    pub fn update_global_hotkey(preset: GlobalHotkeyPreset) {
        STATE.with(|slot| {
            if let Some(state) = slot.borrow().as_ref() {
                state
                    .quick_switcher_item
                    .set_text(quick_switcher_menu_title(preset));
            }
        });
    }

    pub fn hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        // Not `window.window_handle()`: GPUI's inherent method of that name wins.
        match HasWindowHandle::window_handle(window).ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as _),
            _ => None,
        }
    }

    /// Call outside any GPUI update: it delivers window messages synchronously.
    pub fn hide_hwnd(hwnd: windows_sys::Win32::Foundation::HWND) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
        unsafe { ShowWindow(hwnd, SW_HIDE) };
    }

    /// Call outside any GPUI update: it delivers window messages synchronously.
    pub fn show_hwnd(hwnd: windows_sys::Win32::Foundation::HWND) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        unsafe {
            let cmd = if IsIconic(hwnd) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            ShowWindow(hwnd, cmd);
            SetForegroundWindow(hwnd);
        }
        tracing::info!("window shown");
    }
}

/// `xdg_activation_v1.activate(token, surface)` for the main window, on GPUI's own libwayland
/// connection (reached through raw-window-handle) with a private event queue, since GPUI has
/// no API to activate an existing window with an outside token.
#[cfg(target_os = "linux")]
mod wayland_activation {
    use gpui::Window;
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use wayland_backend::client::{Backend, ObjectId};
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_registry, wl_surface::WlSurface};
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::{
        self, XdgActivationV1,
    };

    struct State;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<XdgActivationV1, ()> for State {
        fn event(
            _: &mut Self,
            _: &XdgActivationV1,
            _: xdg_activation_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    pub fn activate(window: &Window, token: &str) -> Result<(), String> {
        let display = HasDisplayHandle::display_handle(window)
            .map_err(|e| e.to_string())?
            .as_raw();
        let surface = HasWindowHandle::window_handle(window)
            .map_err(|e| e.to_string())?
            .as_raw();
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
            (display, surface)
        else {
            return Err("not a Wayland window".into());
        };
        // SAFETY: GPUI's live `wl_display`; a foreign display is not disconnected on drop.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<State>(&conn).map_err(|e| e.to_string())?;
        let activation: XdgActivationV1 = globals
            .bind(&queue.handle(), 1..=1, ())
            .map_err(|e| e.to_string())?;
        // SAFETY: the window's live `wl_surface` proxy, owned by GPUI on this connection.
        let surface_id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }
                .map_err(|e| e.to_string())?;
        let surface = WlSurface::from_id(&conn, surface_id).map_err(|e| e.to_string())?;
        activation.activate(token.to_string(), &surface);
        activation.destroy();
        conn.flush().map_err(|e| e.to_string())?;
        tracing::info!("raised the window with the tray's XDG activation token");
        Ok(())
    }
}

/// Raises the window with the tray host's XDG activation token (Linux / Wayland).
#[cfg(target_os = "linux")]
pub fn show_main_windows_with_activation_token(token: String) {
    desktop::show_main_windows_with_activation_token(token);
}

/// Smoke-test hook (`HORSIE_TEST_HOOKS=1`, `horsie.tray-command`): runs a tray command by name
/// exactly as the tray menu would. Off macOS only; safe from any thread.
pub fn inject_tray_command(name: &str) {
    let cmd = match name {
        "show" => TrayCommand::ShowWindow,
        "quick_switcher" => TrayCommand::OpenQuickSwitcher,
        "new_session" => TrayCommand::NewSession,
        "settings" => TrayCommand::OpenSettings,
        "quit" => TrayCommand::Quit,
        other => {
            tracing::warn!(command = %other, "unknown tray command");
            return;
        }
    };
    #[cfg(not(target_os = "macos"))]
    desktop::send(cmd);
    #[cfg(target_os = "macos")]
    tracing::warn!(?cmd, "tray command hook is not available on macOS");
}

pub fn init_system_tray(
    icon_png: &[u8],
    initial_hotkey: GlobalHotkeyPreset,
    app_title: &str,
) -> futures_mpsc::UnboundedReceiver<TrayCommand> {
    #[cfg(target_os = "macos")]
    {
        macos::init(icon_png, initial_hotkey, app_title)
    }
    #[cfg(not(target_os = "macos"))]
    {
        desktop::init(icon_png, initial_hotkey, app_title)
    }
}

/// Whether closing the window can hide to a tray. Always true on macOS (the menu bar item).
pub fn tray_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        desktop::tray_available()
    }
}

/// Why the global hotkey setting has no effect here (e.g. Wayland), if it doesn't.
pub fn global_hotkey_unsupported_reason() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        desktop::global_hotkey_unsupported_reason()
    }
}

/// Lets tray commands reach the main window off macOS (AppKit finds it on its own there).
#[cfg(not(target_os = "macos"))]
pub fn register_main_window(window: &gpui::Window, cx: &gpui::App) {
    desktop::register_main_window(window, cx);
}

pub fn update_running_sessions(running_count: usize) {
    #[cfg(target_os = "macos")]
    macos::update_running_sessions(running_count);
    #[cfg(not(target_os = "macos"))]
    desktop::update_running_sessions(running_count);
}

pub fn update_global_hotkey(preset: GlobalHotkeyPreset) {
    #[cfg(target_os = "macos")]
    macos::update_global_hotkey(preset);
    #[cfg(not(target_os = "macos"))]
    desktop::update_global_hotkey(preset);
}

pub fn hide_main_windows() {
    #[cfg(target_os = "macos")]
    macos::hide_main_windows();
    #[cfg(not(target_os = "macos"))]
    desktop::hide_main_windows();
}

pub fn show_main_windows() {
    #[cfg(target_os = "macos")]
    macos::show_main_windows();
    #[cfg(not(target_os = "macos"))]
    desktop::show_main_windows();
}

pub fn activate_app_only() {
    #[cfg(target_os = "macos")]
    macos::activate_app_only();
    #[cfg(not(target_os = "macos"))]
    desktop::activate_app_only();
}
