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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    OpenQuickSwitcher,
    NewSession,
    OpenSettings,
    Quit,
}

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

    pub fn display_label(self) -> &'static str {
        match self {
            Self::CmdShiftJ => "⌘⇧J (Cmd+Shift+J)",
            Self::OptionSpace => "⌥Space (Option+Space)",
            Self::CmdShiftSpace => "⌘⇧Space (Cmd+Shift+Space)",
            Self::CtrlSpace => "⌃Space (Ctrl+Space)",
            Self::Disabled => "Disabled",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::CmdShiftJ => "⌘⇧J",
            Self::OptionSpace => "⌥Space",
            Self::CmdShiftSpace => "⌘⇧Space",
            Self::CtrlSpace => "⌃Space",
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

#[cfg(not(target_os = "macos"))]
mod fallback {
    use super::{GlobalHotkeyPreset, TrayCommand};
    use futures::channel::mpsc as futures_mpsc;

    pub fn init(
        _icon_png: &[u8],
        _initial_hotkey: GlobalHotkeyPreset,
        _app_title: &str,
    ) -> futures_mpsc::UnboundedReceiver<TrayCommand> {
        // Stub (#HorsieDev/211 phase 2): no tray icon or global hotkey off macOS yet; every
        // function in this module is a no-op. Called once at startup.
        tracing::info!(os = std::env::consts::OS, "system tray and global hotkey not supported yet");
        let (_tx, rx) = futures_mpsc::unbounded();
        rx
    }

    pub fn update_running_sessions(_running_count: usize) {}

    pub fn update_global_hotkey(_preset: GlobalHotkeyPreset) {}

    pub fn hide_main_windows() {}

    pub fn show_main_windows() {}

    pub fn activate_app_only() {}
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
        fallback::init(icon_png, initial_hotkey, app_title)
    }
}

pub fn update_running_sessions(running_count: usize) {
    #[cfg(target_os = "macos")]
    macos::update_running_sessions(running_count);
    #[cfg(not(target_os = "macos"))]
    fallback::update_running_sessions(running_count);
}

pub fn update_global_hotkey(preset: GlobalHotkeyPreset) {
    #[cfg(target_os = "macos")]
    macos::update_global_hotkey(preset);
    #[cfg(not(target_os = "macos"))]
    fallback::update_global_hotkey(preset);
}

pub fn hide_main_windows() {
    #[cfg(target_os = "macos")]
    macos::hide_main_windows();
    #[cfg(not(target_os = "macos"))]
    fallback::hide_main_windows();
}

pub fn show_main_windows() {
    #[cfg(target_os = "macos")]
    macos::show_main_windows();
    #[cfg(not(target_os = "macos"))]
    fallback::show_main_windows();
}

pub fn activate_app_only() {
    #[cfg(target_os = "macos")]
    macos::activate_app_only();
    #[cfg(not(target_os = "macos"))]
    fallback::activate_app_only();
}
