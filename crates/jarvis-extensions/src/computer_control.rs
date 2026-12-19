use crate::session_store::SessionStore;
use async_trait::async_trait;
use chrono::Utc;
use jarvis_core::{
    COMPUTER_CONTROL_TOOL_NAME, ContentBlock, Extension, ExtensionContext, Hook, HookAction,
    ImageAttachment, Message, ModelRequest, Result, Role, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolResult, ToolRisk, new_id,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Maximum number of `computer_control` screenshot images retained in a single `ModelRequest`
/// to prevent vision token bloat across long multi-step UI sessions.
pub const MAX_RETAINED_SCREENSHOTS: usize = 3;

/// Maximum duration for a single `wait` action (10 seconds).
pub const MAX_WAIT_MS: u64 = 10_000;

/// Maximum number of sub-actions allowed inside a single `batch` call.
pub const MAX_BATCH_ACTIONS: usize = 20;

/// Maximum repeat count for a single `key_press` call.
pub const MAX_KEY_REPEAT: u32 = 50;

/// macOS System Settings deep link for Screen & System Audio Recording permission.
pub const MACOS_SCREEN_RECORDING_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";

/// macOS System Settings deep link for Accessibility permission.
pub const MACOS_ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

// ============================================================================
// Permission verification & enable-gate helpers (cross-platform)
// ============================================================================

/// Live OS permission status required for Computer Control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerControlPermissions {
    /// True on macOS, false on unsupported operating systems.
    pub supported: bool,
    /// True when macOS Screen Recording permission is granted (`CGPreflightScreenCaptureAccess`).
    pub screen_recording: bool,
    /// True when macOS Accessibility permission is granted (`AXIsProcessTrusted`).
    pub accessibility: bool,
}

impl ComputerControlPermissions {
    /// Returns `true` only when the OS is supported and both required permissions are granted.
    pub fn all_granted(self) -> bool {
        self.supported && self.screen_recording && self.accessibility
    }

    /// Human-readable labels for each missing permission.
    pub fn missing_labels(self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if !self.screen_recording {
            missing.push("Screen Recording");
        }
        if !self.accessibility {
            missing.push("Accessibility");
        }
        missing
    }
}

/// Which native macOS permission prompts should be triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PermissionPromptRequest {
    pub request_screen_recording: bool,
    pub request_accessibility: bool,
}

impl PermissionPromptRequest {
    pub fn any(self) -> bool {
        self.request_screen_recording || self.request_accessibility
    }
}

/// Outcome of attempting to enable Computer Control for a space through the permission gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnableComputerControlOutcome {
    /// Both permissions passed verification and the space was persisted as enabled.
    Enabled {
        permissions: ComputerControlPermissions,
    },
    /// One or more permissions were missing (or OS unsupported); the space was kept/reverted
    /// to Disabled in `SessionStore` and native prompts were requested if enabled.
    DeniedMissingPermissions {
        permissions: ComputerControlPermissions,
        prompted: PermissionPromptRequest,
    },
}

/// Performs a live, non-prompting check of macOS Screen Recording & Accessibility permissions.
/// On non-macOS platforms, returns `supported: false` with both permissions `false`.
pub fn check_computer_control_permissions() -> ComputerControlPermissions {
    platform::check_permissions()
}

/// Triggers native macOS permission requests for whichever permissions are flagged in `request`.
/// No-op on non-macOS platforms.
pub fn request_computer_control_permissions(request: PermissionPromptRequest) {
    platform::request_permissions(request);
}

/// Opens a macOS System Settings Privacy & Security pane URL (no-op on non-macOS).
pub fn open_macos_privacy_settings(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = url;
    }
}

/// Permission-gated enable helper with injectable check & prompt callbacks for deterministic testing.
///
/// Guarantees that `space_id` is NEVER left enabled in `SessionStore` unless `check_permissions()`
/// reports `all_granted() == true`.
pub fn enable_space_computer_control_with_checker<FCheck, FPrompt>(
    store: &SessionStore,
    space_id: &str,
    trigger_prompts: bool,
    mut check_permissions: FCheck,
    mut request_permissions: FPrompt,
) -> Result<EnableComputerControlOutcome>
where
    FCheck: FnMut() -> ComputerControlPermissions,
    FPrompt: FnMut(PermissionPromptRequest),
{
    let permissions = check_permissions();
    if permissions.all_granted() {
        store.set_space_computer_control(space_id, true)?;
        return Ok(EnableComputerControlOutcome::Enabled { permissions });
    }

    // Explicitly keep/revert the space to Disabled in SQLite (also validates space_id).
    store.set_space_computer_control(space_id, false)?;

    let prompted = if trigger_prompts && permissions.supported {
        let req = PermissionPromptRequest {
            request_screen_recording: !permissions.screen_recording,
            request_accessibility: !permissions.accessibility,
        };
        if req.any() {
            request_permissions(req);
        }
        req
    } else {
        PermissionPromptRequest::default()
    };

    Ok(EnableComputerControlOutcome::DeniedMissingPermissions {
        permissions,
        prompted,
    })
}

/// Verifies live macOS permissions and enables Computer Control for `space_id` only if both
/// Screen Recording and Accessibility are granted. Otherwise keeps/reverts it to Disabled
/// and optionally triggers native macOS permission prompts for missing permissions.
pub fn enable_space_computer_control(
    store: &SessionStore,
    space_id: &str,
    trigger_prompts: bool,
) -> Result<EnableComputerControlOutcome> {
    enable_space_computer_control_with_checker(
        store,
        space_id,
        trigger_prompts,
        check_computer_control_permissions,
        request_computer_control_permissions,
    )
}

// ============================================================================
// Data types & argument parsing (cross-platform, unit-tested)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub bounds: WindowBounds,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub display_id: u32,
    pub is_main: bool,
    pub bounds: WindowBounds,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub scale_factor: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageOutputFormat {
    #[default]
    Png,
    Jpeg,
}

impl ImageOutputFormat {
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    pub fn media_type(&self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyModifiers {
    pub command: bool,
    pub shift: bool,
    pub control: bool,
    pub option: bool,
}

impl KeyModifiers {
    pub const NONE: Self = Self {
        command: false,
        shift: false,
        control: false,
        option: false,
    };

    pub fn cg_flags(&self) -> u64 {
        let mut flags = 0u64;
        if self.shift {
            flags |= 0x0002_0000; // kCGEventFlagMaskShift
        }
        if self.control {
            flags |= 0x0004_0000; // kCGEventFlagMaskControl
        }
        if self.option {
            flags |= 0x0008_0000; // kCGEventFlagMaskAlternate
        }
        if self.command {
            flags |= 0x0010_0000; // kCGEventFlagMaskCommand
        }
        flags
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeyCombo {
    pub key: String,
    pub keycode: u16,
    pub modifiers: KeyModifiers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSegment {
    Text(String),
    Return,
    Tab,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PostActionScreenshot {
    pub settle_ms: u64,
    pub window_id: Option<u32>,
    pub format: ImageOutputFormat,
    pub grid: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ComputerControlAction {
    ListWindows,
    ScreenInfo,
    InspectUi {
        window_id: Option<u32>,
        pid: Option<i32>,
        app_name: Option<String>,
        max_depth: usize,
        max_elements: usize,
    },
    FocusWindow {
        window_id: Option<u32>,
        pid: Option<i32>,
        app_name: Option<String>,
        window_title: Option<String>,
        screenshot_after: Option<PostActionScreenshot>,
    },
    Screenshot {
        window_id: Option<u32>,
        pid: Option<i32>,
        region: Option<WindowBounds>,
        include_image: bool,
        format: ImageOutputFormat,
        scale_to_logical: bool,
        max_width: Option<u32>,
        grid: bool,
    },
    Click {
        x: f64,
        y: f64,
        window_id: Option<u32>,
        modifiers: KeyModifiers,
        screenshot_after: Option<PostActionScreenshot>,
    },
    DoubleClick {
        x: f64,
        y: f64,
        window_id: Option<u32>,
        modifiers: KeyModifiers,
        screenshot_after: Option<PostActionScreenshot>,
    },
    TripleClick {
        x: f64,
        y: f64,
        window_id: Option<u32>,
        modifiers: KeyModifiers,
        screenshot_after: Option<PostActionScreenshot>,
    },
    RightClick {
        x: f64,
        y: f64,
        window_id: Option<u32>,
        modifiers: KeyModifiers,
        screenshot_after: Option<PostActionScreenshot>,
    },
    Move {
        x: f64,
        y: f64,
        window_id: Option<u32>,
    },
    Drag {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        window_id: Option<u32>,
        steps: usize,
        duration_ms: u64,
        screenshot_after: Option<PostActionScreenshot>,
    },
    Scroll {
        x: Option<f64>,
        y: Option<f64>,
        window_id: Option<u32>,
        delta_x: i32,
        delta_y: i32,
        screenshot_after: Option<PostActionScreenshot>,
    },
    TypeText {
        text: String,
        use_clipboard: bool,
        screenshot_after: Option<PostActionScreenshot>,
    },
    PasteText {
        text: String,
        screenshot_after: Option<PostActionScreenshot>,
    },
    KeyPress {
        combo: ParsedKeyCombo,
        repeat: u32,
        screenshot_after: Option<PostActionScreenshot>,
    },
    Wait {
        ms: u64,
    },
    Batch {
        actions: Vec<ComputerControlAction>,
        delay_ms: u64,
    },
}

/// Checks whether `app_name` is permitted by `allowed_apps` (empty list allows all apps).
pub fn is_app_allowed(app_name: &str, allowed_apps: &[String]) -> bool {
    if allowed_apps.is_empty() {
        return true;
    }
    let lower = app_name.to_ascii_lowercase();
    allowed_apps.iter().any(|pattern| {
        let p = pattern.trim().to_ascii_lowercase();
        !p.is_empty() && lower.contains(&p)
    })
}

/// Splits text into Unicode chunks interleaved with explicit `Return` and `Tab` key events
/// so GPU-rendered apps (GPUI, Electron, Chromium) handle newlines and tabs reliably.
pub fn split_text_for_typing(text: &str) -> Vec<TextSegment> {
    let mut segments = Vec::new();
    let mut buf = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if !buf.is_empty() {
                    segments.push(TextSegment::Text(std::mem::take(&mut buf)));
                }
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                segments.push(TextSegment::Return);
            }
            '\n' => {
                if !buf.is_empty() {
                    segments.push(TextSegment::Text(std::mem::take(&mut buf)));
                }
                segments.push(TextSegment::Return);
            }
            '\t' => {
                if !buf.is_empty() {
                    segments.push(TextSegment::Text(std::mem::take(&mut buf)));
                }
                segments.push(TextSegment::Tab);
            }
            other => buf.push(other),
        }
    }
    if !buf.is_empty() {
        segments.push(TextSegment::Text(buf));
    }
    segments
}

/// Resolves `(x, y)` coordinates, offsetting by `window_bounds` origin when provided.
pub fn resolve_coordinates(x: f64, y: f64, window_bounds: Option<WindowBounds>) -> (f64, f64) {
    match window_bounds {
        Some(b) => (b.x + x, b.y + y),
        None => (x, y),
    }
}

/// Reads `(width, height)` from a PNG file's IHDR chunk header.
pub fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[0..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((width, height))
}

/// Reads `(width, height)` from a JPEG file's SOF marker.
pub fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 4 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        // Standalone markers without length
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        // SOF0..SOF3, SOF5..SOF7, SOF9..SOF11, SOF13..SOF15
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Some((width, height));
        }
        i += seg_len;
    }
    None
}

/// Reads `(width, height)` from PNG or JPEG bytes.
pub fn parse_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    parse_png_dimensions(bytes).or_else(|| parse_jpeg_dimensions(bytes))
}

/// Parses a list of modifier names such as `["cmd", "shift"]`.
pub fn parse_modifiers_array(args: &Value) -> std::result::Result<KeyModifiers, String> {
    let Some(val) = args.get("modifiers") else {
        return Ok(KeyModifiers::NONE);
    };
    if val.is_null() {
        return Ok(KeyModifiers::NONE);
    }
    let arr = val
        .as_array()
        .ok_or_else(|| "Parameter 'modifiers' must be an array of strings.".to_string())?;
    let mut mods = KeyModifiers::NONE;
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| "Every element in 'modifiers' must be a string.".to_string())?;
        match s.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" => mods.command = true,
            "shift" => mods.shift = true,
            "ctrl" | "control" => mods.control = true,
            "alt" | "opt" | "option" => mods.option = true,
            other => {
                return Err(format!(
                    "Unknown modifier '{other}'. Supported modifiers: cmd, shift, ctrl, alt/opt."
                ));
            }
        }
    }
    Ok(mods)
}

/// Parses a key or shortcut combo string such as `"enter"`, `"cmd+k"`, `"cmd+shift+p"`, `"ctrl+c"`.
pub fn parse_key_combo(raw: &str) -> std::result::Result<ParsedKeyCombo, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Parameter 'key' cannot be empty.".to_string());
    }

    let parts: Vec<&str> = trimmed
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("Parameter 'key' cannot be empty.".to_string());
    }

    let mut modifiers = KeyModifiers::NONE;
    let mut main_key: Option<String> = None;

    for (idx, part) in parts.iter().enumerate() {
        let lower = part.to_ascii_lowercase();
        let is_last = idx + 1 == parts.len();
        match lower.as_str() {
            "cmd" | "command" | "meta" | "super" if !is_last => modifiers.command = true,
            "shift" if !is_last => modifiers.shift = true,
            "ctrl" | "control" if !is_last => modifiers.control = true,
            "alt" | "opt" | "option" if !is_last => modifiers.option = true,
            _ => {
                if !is_last {
                    return Err(format!(
                        "Unknown modifier '{part}' in key combo '{trimmed}'. Supported modifiers: cmd, shift, ctrl, alt/opt."
                    ));
                }
                main_key = Some(lower);
            }
        }
    }

    let key = main_key.ok_or_else(|| {
        format!("Key combo '{trimmed}' must end with a non-modifier key (e.g. 'cmd+k', 'enter').")
    })?;
    let keycode = macos_virtual_keycode(&key).ok_or_else(|| {
        format!(
            "Unsupported key '{key}' in key combo '{trimmed}'. Examples: enter, tab, escape, space, backspace, delete, up, down, left, right, home, end, pageup, pagedown, f1-f12, a-z, 0-9."
        )
    })?;

    Ok(ParsedKeyCombo {
        key,
        keycode,
        modifiers,
    })
}

/// Maps normalized key names to macOS virtual keycodes (`HIToolbox/Events.h`).
pub fn macos_virtual_keycode(key: &str) -> Option<u16> {
    match key {
        // Letters (ANSI US layout)
        "a" => Some(0x00),
        "s" => Some(0x01),
        "d" => Some(0x02),
        "f" => Some(0x03),
        "h" => Some(0x04),
        "g" => Some(0x05),
        "z" => Some(0x06),
        "x" => Some(0x07),
        "c" => Some(0x08),
        "v" => Some(0x09),
        "b" => Some(0x0B),
        "q" => Some(0x0C),
        "w" => Some(0x0D),
        "e" => Some(0x0E),
        "r" => Some(0x0F),
        "y" => Some(0x10),
        "t" => Some(0x11),
        "1" => Some(0x12),
        "2" => Some(0x13),
        "3" => Some(0x14),
        "4" => Some(0x15),
        "6" => Some(0x16),
        "5" => Some(0x17),
        "=" | "equal" | "equals" => Some(0x18),
        "9" => Some(0x19),
        "7" => Some(0x1A),
        "-" | "minus" => Some(0x1B),
        "8" => Some(0x1C),
        "0" => Some(0x1D),
        "]" | "rightbracket" => Some(0x1E),
        "o" => Some(0x1F),
        "u" => Some(0x20),
        "[" | "leftbracket" => Some(0x21),
        "i" => Some(0x22),
        "p" => Some(0x23),
        "l" => Some(0x25),
        "j" => Some(0x26),
        "'" | "quote" => Some(0x27),
        "k" => Some(0x28),
        ";" | "semicolon" => Some(0x29),
        "\\" | "backslash" => Some(0x2A),
        "," | "comma" => Some(0x2B),
        "/" | "slash" => Some(0x2C),
        "n" => Some(0x2D),
        "m" => Some(0x2E),
        "." | "period" => Some(0x2F),
        "`" | "grave" | "backtick" => Some(0x32),
        // Control & navigation keys
        "return" | "enter" => Some(0x24),
        "tab" => Some(0x30),
        "space" => Some(0x31),
        "backspace" | "delete_backward" => Some(0x33),
        "escape" | "esc" => Some(0x35),
        "delete" | "forwarddelete" | "del" => Some(0x75),
        "home" => Some(0x73),
        "end" => Some(0x77),
        "pageup" | "page_up" => Some(0x74),
        "pagedown" | "page_down" => Some(0x79),
        "left" | "arrowleft" | "arrow_left" => Some(0x7B),
        "right" | "arrowright" | "arrow_right" => Some(0x7C),
        "down" | "arrowdown" | "arrow_down" => Some(0x7D),
        "up" | "arrowup" | "arrow_up" => Some(0x7E),
        // Function keys
        "f1" => Some(0x7A),
        "f2" => Some(0x78),
        "f3" => Some(0x63),
        "f4" => Some(0x76),
        "f5" => Some(0x60),
        "f6" => Some(0x61),
        "f7" => Some(0x62),
        "f8" => Some(0x64),
        "f9" => Some(0x65),
        "f10" => Some(0x6D),
        "f11" => Some(0x67),
        "f12" => Some(0x6F),
        _ => None,
    }
}

fn parse_opt_u32(args: &Value, key: &str) -> std::result::Result<Option<u32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("Parameter '{key}' must be a non-negative 32-bit integer.")),
    }
}

fn parse_opt_u64(args: &Value, key: &str) -> std::result::Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("Parameter '{key}' must be a non-negative integer.")),
    }
}

fn parse_opt_i32(args: &Value, key: &str) -> std::result::Result<Option<i32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("Parameter '{key}' must be a 32-bit integer.")),
    }
}

fn parse_req_f64(args: &Value, key: &str) -> std::result::Result<f64, String> {
    let val = args
        .get(key)
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("Missing or invalid numeric parameter '{key}'."))?;
    if !val.is_finite() {
        return Err(format!("Parameter '{key}' must be a finite number."));
    }
    Ok(val)
}

fn parse_opt_f64(args: &Value, key: &str) -> std::result::Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_f64()
                .ok_or_else(|| format!("Parameter '{key}' must be a number."))?;
            if !n.is_finite() {
                return Err(format!("Parameter '{key}' must be a finite number."));
            }
            Ok(Some(n))
        }
    }
}

fn parse_opt_nonempty_str(args: &Value, key: &str) -> std::result::Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(format!("Parameter '{key}' must be a string.")),
    }
}

fn parse_image_format(args: &Value) -> std::result::Result<ImageOutputFormat, String> {
    match args.get("format") {
        None | Some(Value::Null) => Ok(ImageOutputFormat::Png),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "png" => Ok(ImageOutputFormat::Png),
            "jpg" | "jpeg" => Ok(ImageOutputFormat::Jpeg),
            other => Err(format!(
                "Unsupported screenshot format '{other}'. Supported formats: 'png', 'jpeg'."
            )),
        },
        Some(_) => Err("Parameter 'format' must be 'png' or 'jpeg'.".to_string()),
    }
}

fn parse_post_action_screenshot(
    args: &Value,
    default_window_id: Option<u32>,
) -> std::result::Result<Option<PostActionScreenshot>, String> {
    let enabled = args
        .get("screenshot_after")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return Ok(None);
    }
    let settle_ms = parse_opt_u64(args, "settle_ms")?.unwrap_or(200).min(5_000);
    let format = parse_image_format(args)?;
    let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(Some(PostActionScreenshot {
        settle_ms,
        window_id: default_window_id,
        format,
        grid,
    }))
}

fn parse_opt_region(args: &Value) -> std::result::Result<Option<WindowBounds>, String> {
    let Some(region_val) = args.get("region") else {
        return Ok(None);
    };
    if region_val.is_null() {
        return Ok(None);
    }
    if !region_val.is_object() {
        return Err("Parameter 'region' must be an object {x, y, width, height}.".to_string());
    }
    let x = parse_req_f64(region_val, "x")?;
    let y = parse_req_f64(region_val, "y")?;
    let width = parse_req_f64(region_val, "width")?;
    let height = parse_req_f64(region_val, "height")?;
    if width <= 0.0 || height <= 0.0 {
        return Err("Region 'width' and 'height' must be greater than 0.".to_string());
    }
    Ok(Some(WindowBounds {
        x,
        y,
        width,
        height,
    }))
}

/// Parses and validates JSON arguments for the `computer_control` tool.
pub fn parse_action(args: &Value) -> std::result::Result<ComputerControlAction, String> {
    parse_action_inner(args, false)
}

fn parse_action_inner(
    args: &Value,
    inside_batch: bool,
) -> std::result::Result<ComputerControlAction, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter 'action'.".to_string())?;

    match action {
        "list_windows" => Ok(ComputerControlAction::ListWindows),
        "screen_info" => Ok(ComputerControlAction::ScreenInfo),
        "inspect_ui" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            let pid = parse_opt_i32(args, "pid")?;
            let app_name = parse_opt_nonempty_str(args, "app_name")?;
            if let Some(p) = pid {
                if p <= 0 {
                    return Err("Parameter 'pid' must be a positive integer.".to_string());
                }
            }
            let max_depth = parse_opt_u32(args, "max_depth")?
                .unwrap_or(4)
                .clamp(1, 8) as usize;
            let max_elements = parse_opt_u32(args, "max_elements")?
                .unwrap_or(120)
                .clamp(1, 300) as usize;
            Ok(ComputerControlAction::InspectUi {
                window_id,
                pid,
                app_name,
                max_depth,
                max_elements,
            })
        }
        "focus_window" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            let pid = parse_opt_i32(args, "pid")?;
            let app_name = parse_opt_nonempty_str(args, "app_name")?;
            let window_title = parse_opt_nonempty_str(args, "window_title")?;
            if window_id.is_none()
                && pid.is_none()
                && app_name.is_none()
                && window_title.is_none()
            {
                return Err(
                    "focus_window requires at least one selector: 'window_id', 'pid', 'app_name', or 'window_title'."
                        .to_string(),
                );
            }
            if let Some(p) = pid {
                if p <= 0 {
                    return Err("Parameter 'pid' must be a positive integer.".to_string());
                }
            }
            let screenshot_after = parse_post_action_screenshot(args, window_id)?;
            Ok(ComputerControlAction::FocusWindow {
                window_id,
                pid,
                app_name,
                window_title,
                screenshot_after,
            })
        }
        "screenshot" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            let pid = parse_opt_i32(args, "pid")?;
            let region = parse_opt_region(args)?;
            let target_count = usize::from(window_id.is_some())
                + usize::from(pid.is_some())
                + usize::from(region.is_some());
            if target_count > 1 {
                return Err(
                    "screenshot accepts at most one target filter: 'window_id', 'pid', or 'region'."
                        .to_string(),
                );
            }
            if let Some(p) = pid {
                if p <= 0 {
                    return Err("Parameter 'pid' must be a positive integer.".to_string());
                }
            }
            let include_image = args
                .get("include_image")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let format = parse_image_format(args)?;
            let scale_to_logical = args
                .get("scale_to_logical")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let max_width = parse_opt_u32(args, "max_width")?;
            if let Some(mw) = max_width {
                if mw < 64 {
                    return Err("Parameter 'max_width' must be at least 64 pixels.".to_string());
                }
            }
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(ComputerControlAction::Screenshot {
                window_id,
                pid,
                region,
                include_image,
                format,
                scale_to_logical,
                max_width,
                grid,
            })
        }
        "click" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            Ok(ComputerControlAction::Click {
                x: parse_req_f64(args, "x")?,
                y: parse_req_f64(args, "y")?,
                window_id,
                modifiers: parse_modifiers_array(args)?,
                screenshot_after: parse_post_action_screenshot(args, window_id)?,
            })
        }
        "double_click" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            Ok(ComputerControlAction::DoubleClick {
                x: parse_req_f64(args, "x")?,
                y: parse_req_f64(args, "y")?,
                window_id,
                modifiers: parse_modifiers_array(args)?,
                screenshot_after: parse_post_action_screenshot(args, window_id)?,
            })
        }
        "triple_click" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            Ok(ComputerControlAction::TripleClick {
                x: parse_req_f64(args, "x")?,
                y: parse_req_f64(args, "y")?,
                window_id,
                modifiers: parse_modifiers_array(args)?,
                screenshot_after: parse_post_action_screenshot(args, window_id)?,
            })
        }
        "right_click" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            Ok(ComputerControlAction::RightClick {
                x: parse_req_f64(args, "x")?,
                y: parse_req_f64(args, "y")?,
                window_id,
                modifiers: parse_modifiers_array(args)?,
                screenshot_after: parse_post_action_screenshot(args, window_id)?,
            })
        }
        "move" => Ok(ComputerControlAction::Move {
            x: parse_req_f64(args, "x")?,
            y: parse_req_f64(args, "y")?,
            window_id: parse_opt_u32(args, "window_id")?,
        }),
        "drag" => {
            let window_id = parse_opt_u32(args, "window_id")?;
            let steps = parse_opt_u32(args, "steps")?.unwrap_or(12).clamp(1, 100) as usize;
            let duration_ms = parse_opt_u64(args, "duration_ms")?
                .unwrap_or(200)
                .min(5_000);
            Ok(ComputerControlAction::Drag {
                from_x: parse_req_f64(args, "from_x")?,
                from_y: parse_req_f64(args, "from_y")?,
                to_x: parse_req_f64(args, "to_x")?,
                to_y: parse_req_f64(args, "to_y")?,
                window_id,
                steps,
                duration_ms,
                screenshot_after: parse_post_action_screenshot(args, window_id)?,
            })
        }
        "scroll" => {
            let x = parse_opt_f64(args, "x")?;
            let y = parse_opt_f64(args, "y")?;
            if x.is_some() != y.is_some() {
                return Err(
                    "scroll requires both 'x' and 'y' when positioning the cursor.".to_string(),
                );
            }
            let window_id = parse_opt_u32(args, "window_id")?;
            if window_id.is_some() && x.is_none() {
                return Err(
                    "scroll with 'window_id' requires both 'x' and 'y' coordinates.".to_string(),
                );
            }
            let delta_x = parse_opt_i32(args, "delta_x")?.unwrap_or(0);
            let delta_y = parse_opt_i32(args, "delta_y")?.unwrap_or(0);
            if delta_x == 0 && delta_y == 0 {
                return Err(
                    "scroll requires non-zero 'delta_x' or 'delta_y' (in pixels).".to_string(),
                );
            }
            Ok(ComputerControlAction::Scroll {
                x,
                y,
                window_id,
                delta_x,
                delta_y,
                screenshot_after: parse_post_action_screenshot(args, window_id)?,
            })
        }
        "type_text" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing required string parameter 'text'.".to_string())?;
            if text.is_empty() {
                return Err("Parameter 'text' cannot be empty.".to_string());
            }
            let use_clipboard = args
                .get("use_clipboard")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Ok(ComputerControlAction::TypeText {
                text: text.to_string(),
                use_clipboard,
                screenshot_after: parse_post_action_screenshot(args, None)?,
            })
        }
        "paste_text" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing required string parameter 'text'.".to_string())?;
            if text.is_empty() {
                return Err("Parameter 'text' cannot be empty.".to_string());
            }
            Ok(ComputerControlAction::PasteText {
                text: text.to_string(),
                screenshot_after: parse_post_action_screenshot(args, None)?,
            })
        }
        "key_press" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing required string parameter 'key'.".to_string())?;
            let combo = parse_key_combo(key)?;
            let repeat = parse_opt_u32(args, "repeat")?.unwrap_or(1);
            if repeat == 0 || repeat > MAX_KEY_REPEAT {
                return Err(format!(
                    "Parameter 'repeat' must be between 1 and {MAX_KEY_REPEAT}."
                ));
            }
            Ok(ComputerControlAction::KeyPress {
                combo,
                repeat,
                screenshot_after: parse_post_action_screenshot(args, None)?,
            })
        }
        "wait" => {
            let ms = parse_opt_u64(args, "ms")?
                .ok_or_else(|| "Missing required integer parameter 'ms'.".to_string())?;
            if ms == 0 || ms > MAX_WAIT_MS {
                return Err(format!(
                    "Parameter 'ms' must be between 1 and {MAX_WAIT_MS}."
                ));
            }
            Ok(ComputerControlAction::Wait { ms })
        }
        "batch" => {
            if inside_batch {
                return Err("Nested 'batch' actions are not supported.".to_string());
            }
            let arr = args
                .get("actions")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "batch requires an 'actions' array of action objects.".to_string())?;
            if arr.is_empty() || arr.len() > MAX_BATCH_ACTIONS {
                return Err(format!(
                    "batch 'actions' must contain between 1 and {MAX_BATCH_ACTIONS} steps."
                ));
            }
            let delay_ms = parse_opt_u64(args, "delay_ms")?.unwrap_or(100).min(5_000);
            let mut parsed = Vec::with_capacity(arr.len());
            for (idx, step) in arr.iter().enumerate() {
                let sub = parse_action_inner(step, true)
                    .map_err(|e| format!("batch step {}: {e}", idx + 1))?;
                parsed.push(sub);
            }
            Ok(ComputerControlAction::Batch {
                actions: parsed,
                delay_ms,
            })
        }
        other => Err(format!(
            "Unknown computer_control action '{other}'. Supported actions: list_windows, screen_info, inspect_ui, focus_window, screenshot, click, double_click, triple_click, right_click, move, drag, scroll, type_text, paste_text, key_press, wait, batch."
        )),
    }
}

/// Finds the best matching window for `focus_window` / `inspect_ui` selectors.
pub fn match_window<'a>(
    windows: &'a [WindowInfo],
    window_id: Option<u32>,
    pid: Option<i32>,
    app_name: Option<&str>,
    window_title: Option<&str>,
) -> Option<&'a WindowInfo> {
    let app_lower = app_name.map(|s| s.to_ascii_lowercase());
    let title_lower = window_title.map(|s| s.to_ascii_lowercase());

    windows.iter().find(|w| {
        if let Some(id) = window_id {
            if w.window_id != id {
                return false;
            }
        }
        if let Some(p) = pid {
            if w.pid != p {
                return false;
            }
        }
        if let Some(ref app) = app_lower {
            if !w.app_name.to_ascii_lowercase().contains(app) {
                return false;
            }
        }
        if let Some(ref title) = title_lower {
            if !w.title.to_ascii_lowercase().contains(title) {
                return false;
            }
        }
        true
    })
}

/// Prunes older `computer_control` screenshot image attachments from an in-flight `ModelRequest`,
/// keeping only the `max_keep` most recent images while preserving all text metadata & file paths.
pub fn prune_old_computer_control_screenshots(messages: &mut [Message], max_keep: usize) -> usize {
    let mut kept = 0usize;
    let mut pruned = 0usize;
    for msg in messages.iter_mut().rev() {
        if msg.role != Role::Tool {
            continue;
        }
        for block in msg.content.iter_mut().rev() {
            if let ContentBlock::ToolResult(res) = block {
                if res.tool_name != COMPUTER_CONTROL_TOOL_NAME {
                    continue;
                }
                let mut i = res.content.len();
                while i > 0 {
                    i -= 1;
                    if matches!(res.content[i], ContentBlock::Image(_)) {
                        if kept < max_keep {
                            kept += 1;
                        } else {
                            res.content.remove(i);
                            pruned += 1;
                        }
                    }
                }
            }
        }
    }
    pruned
}

// ============================================================================
// Dynamic Gate Hook & Screenshot History Pruning
// ============================================================================

struct ComputerControlGateHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for ComputerControlGateHook {
    fn id(&self) -> &str {
        "jarvis.computer_control_gate"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        if !self.store.is_computer_control_enabled_for_session(session_id) {
            request
                .tools
                .retain(|t| t.name != COMPUTER_CONTROL_TOOL_NAME);
        }
        // Keep context windows lean by pruning older computer_control screenshots from the request.
        prune_old_computer_control_screenshots(&mut request.messages, MAX_RETAINED_SCREENSHOTS);
        Ok(HookAction::Continue)
    }

    async fn before_tool_call(&self, session_id: &str, call: &mut ToolCall) -> Result<HookAction> {
        if call.name == COMPUTER_CONTROL_TOOL_NAME
            && !self.store.is_computer_control_enabled_for_session(session_id)
        {
            let reason = if self
                .store
                .get_bot_by_session_id(session_id)
                .ok()
                .flatten()
                .is_some()
            {
                "Space Manager Bots cannot use Computer Control. Delegate desktop/UI tasks to a coding session via `space_sessions`."
            } else {
                let ctx = self.store.space_policy_for_session(session_id);
                if ctx.in_space {
                    "Computer Control is disabled for this space. Enable it in Space Settings to grant access."
                } else {
                    "Computer Control is only available inside a space with Computer Control enabled."
                }
            };
            return Ok(HookAction::Block(reason.to_string()));
        }
        Ok(HookAction::Continue)
    }
}

// ============================================================================
// Tool Implementation
// ============================================================================

pub struct ComputerControlTool {
    store: Arc<SessionStore>,
}

impl ComputerControlTool {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for ComputerControlTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: COMPUTER_CONTROL_TOOL_NAME.to_string(),
            description: "Inspect and interact with macOS desktop windows (opt-in per space). \
                Supports listing windows, screen/cursor info, Accessibility UI tree inspection, \
                native window focusing, Retina-normalized 1x screenshots (PNG/JPEG, optional 100pt coordinate grid), \
                mouse actions (click, double_click, triple_click, right_click with optional modifiers, move, drag, scroll), \
                typing/pasting text, key shortcuts (with repeat), wait, batching multiple actions, and screenshot_after. \
                Requires macOS Screen Recording (screenshots/window titles) and Accessibility (input/UI tree) permissions."
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "list_windows",
                            "screen_info",
                            "inspect_ui",
                            "focus_window",
                            "screenshot",
                            "click",
                            "double_click",
                            "triple_click",
                            "right_click",
                            "move",
                            "drag",
                            "scroll",
                            "type_text",
                            "paste_text",
                            "key_press",
                            "wait",
                            "batch"
                        ],
                        "description": "Computer control operation to perform."
                    },
                    "window_id": {
                        "type": "integer",
                        "description": "Target macOS CGWindowID (for focus_window, screenshot, inspect_ui, or window-relative coordinates)."
                    },
                    "pid": {
                        "type": "integer",
                        "description": "Target process ID (for focus_window, screenshot, or inspect_ui)."
                    },
                    "app_name": {
                        "type": "string",
                        "description": "Case-insensitive app name substring (for focus_window or inspect_ui)."
                    },
                    "window_title": {
                        "type": "string",
                        "description": "Case-insensitive window title substring (for focus_window)."
                    },
                    "region": {
                        "type": "object",
                        "description": "Screen capture rectangle in logical screen points (for screenshot).",
                        "properties": {
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "width": { "type": "number" },
                            "height": { "type": "number" }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "include_image": {
                        "type": "boolean",
                        "description": "Attach captured image to tool result (default: true, for screenshot)."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["png", "jpeg"],
                        "description": "Screenshot image format (default: 'png'; 'jpeg' produces much smaller payloads)."
                    },
                    "scale_to_logical": {
                        "type": "boolean",
                        "description": "Downscale Retina 2x screenshots to 1x logical point dimensions for 1:1 click coordinate alignment (default: true)."
                    },
                    "max_width": {
                        "type": "integer",
                        "description": "Optional maximum image width in pixels for screenshot downscaling (minimum 64)."
                    },
                    "grid": {
                        "type": "boolean",
                        "description": "Draw a 100pt coordinate grid & ruler labels onto the screenshot (default: false)."
                    },
                    "x": {
                        "type": "number",
                        "description": "Horizontal coordinate in logical screen points (or window-relative when window_id is provided)."
                    },
                    "y": {
                        "type": "number",
                        "description": "Vertical coordinate in logical screen points (or window-relative when window_id is provided)."
                    },
                    "from_x": { "type": "number", "description": "Drag start X coordinate (for drag)." },
                    "from_y": { "type": "number", "description": "Drag start Y coordinate (for drag)." },
                    "to_x": { "type": "number", "description": "Drag end X coordinate (for drag)." },
                    "to_y": { "type": "number", "description": "Drag end Y coordinate (for drag)." },
                    "steps": { "type": "integer", "description": "Interpolation steps for drag (default: 12, max: 100)." },
                    "duration_ms": { "type": "integer", "description": "Total drag duration in ms (default: 200, max: 5000)." },
                    "modifiers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional modifier keys held during click/double_click/triple_click/right_click (e.g. ['cmd'], ['shift'])."
                    },
                    "delta_x": { "type": "integer", "description": "Horizontal scroll delta in pixels (for scroll)." },
                    "delta_y": { "type": "integer", "description": "Vertical scroll delta in pixels (positive up, negative down; for scroll)." },
                    "text": { "type": "string", "description": "Unicode text to type or paste (for type_text / paste_text)." },
                    "use_clipboard": { "type": "boolean", "description": "Use clipboard paste instead of keystrokes in type_text (default: false)." },
                    "key": { "type": "string", "description": "Key or shortcut combo (e.g. 'enter', 'tab', 'escape', 'cmd+k', 'cmd+shift+p', 'ctrl+c')." },
                    "repeat": { "type": "integer", "description": "Number of times to press the key (default: 1, max: 50; for key_press)." },
                    "ms": { "type": "integer", "description": "Milliseconds to sleep (1..10000; for wait)." },
                    "max_depth": { "type": "integer", "description": "Max AX tree traversal depth (default: 4, max: 8; for inspect_ui)." },
                    "max_elements": { "type": "integer", "description": "Max AX elements returned (default: 120, max: 300; for inspect_ui)." },
                    "screenshot_after": { "type": "boolean", "description": "Automatically capture a screenshot after an interactive action completes (default: false)." },
                    "settle_ms": { "type": "integer", "description": "Delay in ms before taking screenshot_after (default: 200, max: 5000)." },
                    "actions": {
                        "type": "array",
                        "items": { "type": "object" },
                        "description": "Sequential list of sub-action objects (1..20; for batch)."
                    },
                    "delay_ms": { "type": "integer", "description": "Delay in ms between batch steps (default: 100, max: 5000)." }
                },
                "required": ["action"]
            }),
        }
    }

    fn risk(&self) -> ToolRisk {
        ToolRisk::HighRisk
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        // Defense-in-depth dynamic permission check
        if !self
            .store
            .is_computer_control_enabled_for_session(&ctx.session_id)
        {
            let msg = if self
                .store
                .get_bot_by_session_id(&ctx.session_id)
                .ok()
                .flatten()
                .is_some()
            {
                "Space Manager Bots cannot use Computer Control. Delegate desktop/UI tasks to a coding session via `space_sessions`."
            } else {
                let policy_ctx = self.store.space_policy_for_session(&ctx.session_id);
                if policy_ctx.in_space {
                    "Computer Control is disabled for this space. Enable Computer Control in Space Settings to grant access."
                } else {
                    "Computer Control is unavailable outside a space."
                }
            };
            return Ok(ToolResult::error(&call.id, &call.name, msg));
        }

        let allowed_apps = self
            .store
            .computer_control_allowed_apps_for_session(&ctx.session_id);

        let action = match parse_action(&call.arguments) {
            Ok(a) => a,
            Err(msg) => return Ok(ToolResult::error(&call.id, &call.name, msg)),
        };

        let call_id = call.id.clone();
        let call_name = call.name.clone();
        let cancel = ctx.cancel.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            platform::execute_action(action, &allowed_apps, &cancel)
        })
        .await;

        match outcome {
            Ok(Ok(blocks)) => Ok(ToolResult {
                tool_call_id: call_id,
                tool_name: call_name,
                content: blocks,
                is_error: false,
            }),
            Ok(Err(err_msg)) => Ok(ToolResult::error(&call_id, &call_name, err_msg)),
            Err(join_err) => Ok(ToolResult::error(
                &call_id,
                &call_name,
                format!("computer_control worker task failed: {join_err}"),
            )),
        }
    }
}

// ============================================================================
// Extension Registration
// ============================================================================

pub struct ComputerControlExtension {
    store: Arc<SessionStore>,
}

impl ComputerControlExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for ComputerControlExtension {
    fn id(&self) -> &str {
        "jarvis.extension.computer_control"
    }

    fn name(&self) -> &str {
        "Optional Per-Space Computer Control"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(ComputerControlGateHook {
            store: self.store.clone(),
        }));
        ctx.register_tool(Arc::new(ComputerControlTool::new(self.store.clone())));
        Ok(())
    }
}

fn screenshot_output_path(format: ImageOutputFormat) -> std::result::Result<PathBuf, String> {
    let ext = format.extension();
    let dir = jarvis_core::data_dir().join("screenshots");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        let fallback = std::env::temp_dir().join("jarvis_screenshots");
        std::fs::create_dir_all(&fallback)
            .map_err(|e2| format!("Failed to create screenshot directory: {e}; fallback: {e2}"))?;
        let ts = Utc::now().format("%Y%m%d_%H%M%S");
        let short_id = &new_id()[..8];
        return Ok(fallback.join(format!("screenshot_{ts}_{short_id}.{ext}")));
    }
    let ts = Utc::now().format("%Y%m%d_%H%M%S");
    let short_id = &new_id()[..8];
    Ok(dir.join(format!("screenshot_{ts}_{short_id}.{ext}")))
}

// ============================================================================
// macOS Platform Backend
// ============================================================================

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::{CString, c_char, c_void};
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Duration;

    type CFTypeRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFURLRef = *const c_void;
    type CGEventRef = *const c_void;
    type CGImageRef = *const c_void;
    type CGContextRef = *const c_void;
    type CGColorSpaceRef = *const c_void;
    type CGImageSourceRef = *const c_void;
    type CGImageDestinationRef = *const c_void;
    type AXUIElementRef = *const c_void;
    type AXValueRef = *const c_void;
    type Id = *mut c_void;
    type Sel = *const c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT32_TYPE: i32 = 3;
    const K_CF_NUMBER_SINT64_TYPE: i32 = 4;
    const K_CF_URL_POSIX_PATH_STYLE: isize = 0;

    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
    const K_CG_NULL_WINDOW_ID: u32 = 0;

    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
    const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
    const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
    const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_BITMAP_BYTE_ORDER_32_BIG: u32 = 4 << 12;

    const K_AX_VALUE_CGPOINT_TYPE: i32 = 1;
    const K_AX_VALUE_CGSIZE_TYPE: i32 = 2;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
        fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFStringGetLength(the_string: CFStringRef) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFNumberGetValue(number: CFNumberRef, the_type: i32, value_ptr: *mut c_void) -> u8;
        fn CFBooleanGetValue(boolean: CFTypeRef) -> u8;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFArrayGetTypeID() -> usize;
        fn CFURLCreateWithFileSystemPath(
            allocator: CFTypeRef,
            file_path: CFStringRef,
            path_style: isize,
            is_directory: u8,
        ) -> CFURLRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
        fn CGRectMakeWithDictionaryRepresentation(
            dict: CFDictionaryRef,
            rect: *mut CGRect,
        ) -> bool;
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
        fn CGMainDisplayID() -> u32;
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGDisplayPixelsWide(display: u32) -> usize;
        fn CGDisplayPixelsHigh(display: u32) -> usize;
        fn CGEventCreate(source: CFTypeRef) -> CGEventRef;
        fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
        fn CGEventCreateMouseEvent(
            source: CFTypeRef,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> CGEventRef;
        fn CGEventCreateScrollWheelEvent2(
            source: CFTypeRef,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CGEventRef;
        fn CGEventCreateKeyboardEvent(
            source: CFTypeRef,
            virtual_key: u16,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventKeyboardSetUnicodeString(
            event: CGEventRef,
            string_length: usize,
            unicode_string: *const u16,
        );
        fn CGEventSetFlags(event: CGEventRef, flags: u64);
        fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
        fn CGEventPost(tap: u32, event: CGEventRef);
        fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        fn CGColorSpaceRelease(space: CGColorSpaceRef);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CGColorSpaceRef,
            bitmap_info: u32,
        ) -> CGContextRef;
        fn CGBitmapContextCreateImage(context: CGContextRef) -> CGImageRef;
        fn CGContextDrawImage(context: CGContextRef, rect: CGRect, image: CGImageRef);
        fn CGContextRelease(context: CGContextRef);
        fn CGImageGetWidth(image: CGImageRef) -> usize;
        fn CGImageGetHeight(image: CGImageRef) -> usize;
        fn CGImageRelease(image: CGImageRef);
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageSourceCreateWithURL(url: CFURLRef, options: CFDictionaryRef) -> CGImageSourceRef;
        fn CGImageSourceCreateImageAtIndex(
            isrc: CGImageSourceRef,
            index: usize,
            options: CFDictionaryRef,
        ) -> CGImageRef;
        fn CGImageDestinationCreateWithURL(
            url: CFURLRef,
            uti: CFStringRef,
            count: usize,
            options: CFDictionaryRef,
        ) -> CGImageDestinationRef;
        fn CGImageDestinationAddImage(
            idst: CGImageDestinationRef,
            image: CGImageRef,
            properties: CFDictionaryRef,
        );
        fn CGImageDestinationFinalize(idst: CGImageDestinationRef) -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: CFStringRef;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
        fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> i32;
        fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> i32;
        fn AXValueGetValue(value: AXValueRef, the_type: i32, value_ptr: *mut c_void) -> bool;
    }

    #[link(name = "AppKit", kind = "framework")]
    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }

    fn check_cancelled(cancel: &CancellationToken) -> std::result::Result<(), String> {
        if cancel.is_cancelled() {
            return Err("computer_control action was cancelled.".to_string());
        }
        Ok(())
    }

    fn sleep_cancellable(ms: u64, cancel: &CancellationToken) -> std::result::Result<(), String> {
        let mut remaining = ms;
        while remaining > 0 {
            check_cancelled(cancel)?;
            let slice = remaining.min(50);
            thread::sleep(Duration::from_millis(slice));
            remaining -= slice;
        }
        check_cancelled(cancel)
    }

    pub fn check_permissions() -> ComputerControlPermissions {
        let screen_recording = unsafe { CGPreflightScreenCaptureAccess() };
        let accessibility = unsafe { AXIsProcessTrusted() };
        ComputerControlPermissions {
            supported: true,
            screen_recording,
            accessibility,
        }
    }

    pub fn request_permissions(request: PermissionPromptRequest) {
        if request.request_screen_recording {
            unsafe {
                let _ = CGRequestScreenCaptureAccess();
            }
        }
        if request.request_accessibility {
            let key = unsafe { kAXTrustedCheckOptionPrompt } as *const c_void;
            let val = unsafe { kCFBooleanTrue } as *const c_void;
            if !key.is_null() && !val.is_null() {
                let keys = [key];
                let values = [val];
                let options = unsafe {
                    CFDictionaryCreate(
                        std::ptr::null(),
                        keys.as_ptr(),
                        values.as_ptr(),
                        1,
                        &raw const kCFTypeDictionaryKeyCallBacks as *const c_void,
                        &raw const kCFTypeDictionaryValueCallBacks as *const c_void,
                    )
                };
                if !options.is_null() {
                    unsafe {
                        let _ = AXIsProcessTrustedWithOptions(options);
                        CFRelease(options);
                    }
                }
            }
        }
    }

    fn require_accessibility_permission() -> std::result::Result<(), String> {
        let trusted = unsafe { AXIsProcessTrusted() };
        if !trusted {
            return Err(
                "macOS Accessibility permission is required for mouse, keyboard, and UI inspection. \
                 Grant access to Jarvis (or your terminal/host app) in System Settings → \
                 Privacy & Security → Accessibility, then retry."
                    .to_string(),
            );
        }
        Ok(())
    }

    fn require_screen_recording_permission() -> std::result::Result<(), String> {
        let allowed = unsafe { CGPreflightScreenCaptureAccess() };
        if !allowed {
            return Err(
                "macOS Screen Recording permission is required to capture screenshots. \
                 Grant access to Jarvis (or your terminal/host app) in System Settings → \
                 Privacy & Security → Screen & System Audio Recording, then restart Jarvis."
                    .to_string(),
            );
        }
        Ok(())
    }

    unsafe fn cf_string_from_str(s: &str) -> CFStringRef {
        let cstr = CString::new(s).expect("string contains NUL");
        unsafe {
            CFStringCreateWithCString(std::ptr::null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        }
    }

    unsafe fn cf_string_to_rust(cf_str: CFStringRef) -> Option<String> {
        if cf_str.is_null() {
            return None;
        }
        let len = unsafe { CFStringGetLength(cf_str) };
        let max_size =
            unsafe { CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) } + 1;
        if max_size <= 0 {
            return None;
        }
        let mut buf = vec![0u8; max_size as usize];
        let ok = unsafe {
            CFStringGetCString(
                cf_str,
                buf.as_mut_ptr() as *mut c_char,
                max_size,
                K_CF_STRING_ENCODING_UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..nul_pos].to_vec()).ok()
    }

    unsafe fn dict_get_i64(dict: CFDictionaryRef, key: CFStringRef) -> Option<i64> {
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        if val.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        let ok = unsafe {
            CFNumberGetValue(
                val,
                K_CF_NUMBER_SINT64_TYPE,
                (&mut out as *mut i64).cast::<c_void>(),
            )
        };
        if ok != 0 {
            return Some(out);
        }
        let mut out32: i32 = 0;
        let ok32 = unsafe {
            CFNumberGetValue(
                val,
                K_CF_NUMBER_SINT32_TYPE,
                (&mut out32 as *mut i32).cast::<c_void>(),
            )
        };
        if ok32 != 0 { Some(out32 as i64) } else { None }
    }

    unsafe fn dict_get_string(dict: CFDictionaryRef, key: CFStringRef) -> Option<String> {
        let val = unsafe { CFDictionaryGetValue(dict, key) };
        unsafe { cf_string_to_rust(val) }
    }

    /// Returns `(pid, app_name)` of the currently frontmost macOS application using `NSWorkspace`.
    fn frontmost_application() -> Option<(i32, String)> {
        unsafe {
            let ws_cls = objc_getClass(c"NSWorkspace".as_ptr());
            if ws_cls.is_null() {
                return None;
            }
            let sel_shared = sel_registerName(c"sharedWorkspace".as_ptr());
            let sel_front = sel_registerName(c"frontmostApplication".as_ptr());
            let sel_pid = sel_registerName(c"processIdentifier".as_ptr());
            let sel_name = sel_registerName(c"localizedName".as_ptr());

            let msg_id: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as *const ());
            let msg_pid: unsafe extern "C" fn(Id, Sel) -> i32 = std::mem::transmute(objc_msgSend as *const ());

            let ws = msg_id(ws_cls, sel_shared);
            if ws.is_null() {
                return None;
            }
            let app = msg_id(ws, sel_front);
            if app.is_null() {
                return None;
            }
            let pid = msg_pid(app, sel_pid);
            let ns_name = msg_id(app, sel_name);
            let name = cf_string_to_rust(ns_name.cast_const()).unwrap_or_default();
            Some((pid, name))
        }
    }

    /// Activates an app by PID natively via `NSRunningApplication` (no AppleEvents/osascript needed!).
    fn activate_app_by_pid_native(pid: i32) -> bool {
        unsafe {
            let cls = objc_getClass(c"NSRunningApplication".as_ptr());
            if cls.is_null() {
                return false;
            }
            let sel_with_pid = sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr());
            let sel_activate = sel_registerName(c"activateWithOptions:".as_ptr());

            let msg_with_pid: unsafe extern "C" fn(Id, Sel, i32) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let msg_activate: unsafe extern "C" fn(Id, Sel, usize) -> bool =
                std::mem::transmute(objc_msgSend as *const ());

            let app = msg_with_pid(cls, sel_with_pid, pid);
            if app.is_null() {
                return false;
            }
            // NSApplicationActivateAllWindows (1 << 0) | NSApplicationActivateIgnoringOtherApps (1 << 1)
            msg_activate(app, sel_activate, 3)
        }
    }

    /// Raises a specific window of `pid` matching `title_substring` via native Accessibility API.
    fn raise_window_by_title_ax(pid: i32, title_substring: &str) {
        if !unsafe { AXIsProcessTrusted() } {
            return;
        }
        unsafe {
            let app_el = AXUIElementCreateApplication(pid);
            if app_el.is_null() {
                return;
            }
            let k_windows = cf_string_from_str("AXWindows");
            let k_title = cf_string_from_str("AXTitle");
            let k_raise = cf_string_from_str("AXRaise");

            let mut windows_ref: CFTypeRef = std::ptr::null();
            if AXUIElementCopyAttributeValue(app_el, k_windows, &mut windows_ref) == 0
                && !windows_ref.is_null()
                && CFGetTypeID(windows_ref) == CFArrayGetTypeID()
            {
                let count = CFArrayGetCount(windows_ref);
                let needle = title_substring.to_ascii_lowercase();
                for i in 0..count {
                    let win = CFArrayGetValueAtIndex(windows_ref, i);
                    if win.is_null() {
                        continue;
                    }
                    let mut title_ref: CFTypeRef = std::ptr::null();
                    if AXUIElementCopyAttributeValue(win, k_title, &mut title_ref) == 0
                        && !title_ref.is_null()
                    {
                        if let Some(title) = cf_string_to_rust(title_ref) {
                            if title.to_ascii_lowercase().contains(&needle) {
                                let _ = AXUIElementPerformAction(win, k_raise);
                                CFRelease(title_ref);
                                break;
                            }
                        }
                        CFRelease(title_ref);
                    }
                }
                CFRelease(windows_ref);
            }

            CFRelease(k_windows);
            CFRelease(k_title);
            CFRelease(k_raise);
            CFRelease(app_el);
        }
    }

    fn enforce_app_allowlist(
        app_name: &str,
        allowed_apps: &[String],
    ) -> std::result::Result<(), String> {
        if is_app_allowed(app_name, allowed_apps) {
            return Ok(());
        }
        Err(format!(
            "Target app '{}' is blocked by this space's Computer Control allowlist ({}). Update Allowed Apps in Space Settings to permit it.",
            app_name,
            allowed_apps.join(", ")
        ))
    }

    fn enforce_frontmost_allowlist(allowed_apps: &[String]) -> std::result::Result<(), String> {
        if allowed_apps.is_empty() {
            return Ok(());
        }
        match frontmost_application() {
            Some((_, name)) => enforce_app_allowlist(&name, allowed_apps),
            None => Err(format!(
                "Could not determine frontmost application to verify Computer Control allowlist ({}).",
                allowed_apps.join(", ")
            )),
        }
    }

    fn list_visible_windows() -> std::result::Result<Vec<WindowInfo>, String> {
        unsafe {
            let options =
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
            let list = CGWindowListCopyWindowInfo(options, K_CG_NULL_WINDOW_ID);
            if list.is_null() {
                return Err("CoreGraphics failed to enumerate visible windows.".to_string());
            }

            let k_number = cf_string_from_str("kCGWindowNumber");
            let k_pid = cf_string_from_str("kCGWindowOwnerPID");
            let k_owner = cf_string_from_str("kCGWindowOwnerName");
            let k_name = cf_string_from_str("kCGWindowName");
            let k_bounds = cf_string_from_str("kCGWindowBounds");
            let k_layer = cf_string_from_str("kCGWindowLayer");

            let count = CFArrayGetCount(list);
            let mut windows = Vec::new();
            for i in 0..count {
                let dict = CFArrayGetValueAtIndex(list, i);
                if dict.is_null() {
                    continue;
                }
                let layer = dict_get_i64(dict, k_layer).unwrap_or(-1);
                if layer != 0 {
                    continue;
                }
                let Some(window_id) =
                    dict_get_i64(dict, k_number).and_then(|v| u32::try_from(v).ok())
                else {
                    continue;
                };
                let Some(pid) = dict_get_i64(dict, k_pid).and_then(|v| i32::try_from(v).ok())
                else {
                    continue;
                };
                let app_name = dict_get_string(dict, k_owner).unwrap_or_default();
                let title = dict_get_string(dict, k_name).unwrap_or_default();

                let bounds_dict = CFDictionaryGetValue(dict, k_bounds);
                let mut rect = CGRect::default();
                if bounds_dict.is_null()
                    || !CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut rect)
                {
                    continue;
                }
                if rect.size.width <= 1.0 || rect.size.height <= 1.0 {
                    continue;
                }

                windows.push(WindowInfo {
                    window_id,
                    pid,
                    app_name,
                    title,
                    bounds: WindowBounds {
                        x: rect.origin.x,
                        y: rect.origin.y,
                        width: rect.size.width,
                        height: rect.size.height,
                    },
                });
            }

            CFRelease(k_number);
            CFRelease(k_pid);
            CFRelease(k_owner);
            CFRelease(k_name);
            CFRelease(k_bounds);
            CFRelease(k_layer);
            CFRelease(list);

            Ok(windows)
        }
    }

    fn get_screen_info() -> std::result::Result<(Vec<DisplayInfo>, (f64, f64)), String> {
        unsafe {
            let main_id = CGMainDisplayID();
            let mut ids = [0u32; 16];
            let mut count = 0u32;
            let err = CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count);
            if err != 0 {
                return Err(format!("CGGetActiveDisplayList failed with code {err}"));
            }
            let mut displays = Vec::with_capacity(count as usize);
            for &id in &ids[..count as usize] {
                let rect = CGDisplayBounds(id);
                let pw = CGDisplayPixelsWide(id) as u32;
                let ph = CGDisplayPixelsHigh(id) as u32;
                let scale = if rect.size.width > 0.0 {
                    (pw as f64 / rect.size.width * 100.0).round() / 100.0
                } else {
                    1.0
                };
                displays.push(DisplayInfo {
                    display_id: id,
                    is_main: id == main_id,
                    bounds: WindowBounds {
                        x: rect.origin.x,
                        y: rect.origin.y,
                        width: rect.size.width,
                        height: rect.size.height,
                    },
                    pixel_width: pw,
                    pixel_height: ph,
                    scale_factor: scale,
                });
            }

            let ev = CGEventCreate(std::ptr::null());
            let cursor = if !ev.is_null() {
                let pt = CGEventGetLocation(ev);
                CFRelease(ev);
                (pt.x, pt.y)
            } else {
                (0.0, 0.0)
            };

            Ok((displays, cursor))
        }
    }

    fn lookup_window(window_id: u32) -> std::result::Result<WindowInfo, String> {
        let windows = list_visible_windows()?;
        windows
            .into_iter()
            .find(|w| w.window_id == window_id)
            .ok_or_else(|| {
                format!(
                    "Window with window_id={window_id} was not found among visible on-screen windows."
                )
            })
    }

    fn resolve_target_point(
        x: f64,
        y: f64,
        window_id: Option<u32>,
        allowed_apps: &[String],
    ) -> std::result::Result<CGPoint, String> {
        let bounds = match window_id {
            Some(id) => {
                let win = lookup_window(id)?;
                enforce_app_allowlist(&win.app_name, allowed_apps)?;
                Some(win.bounds)
            }
            None => {
                enforce_frontmost_allowlist(allowed_apps)?;
                None
            }
        };
        let (sx, sy) = resolve_coordinates(x, y, bounds);
        Ok(CGPoint { x: sx, y: sy })
    }

    fn post_mouse_event(
        event_type: u32,
        point: CGPoint,
        button: u32,
        click_state: Option<i64>,
        modifiers: KeyModifiers,
    ) -> std::result::Result<(), String> {
        unsafe {
            let ev = CGEventCreateMouseEvent(std::ptr::null(), event_type, point, button);
            if ev.is_null() {
                return Err("CoreGraphics failed to create mouse event.".to_string());
            }
            if let Some(state) = click_state {
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, state);
            }
            let flags = modifiers.cg_flags();
            if flags != 0 {
                CGEventSetFlags(ev, flags);
            }
            CGEventPost(K_CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
        Ok(())
    }

    fn post_key_event(keycode: u16, modifiers: KeyModifiers) -> std::result::Result<(), String> {
        let flags = modifiers.cg_flags();
        unsafe {
            let down = CGEventCreateKeyboardEvent(std::ptr::null(), keycode, true);
            let up = CGEventCreateKeyboardEvent(std::ptr::null(), keycode, false);
            if down.is_null() || up.is_null() {
                if !down.is_null() {
                    CFRelease(down);
                }
                if !up.is_null() {
                    CFRelease(up);
                }
                return Err("CoreGraphics failed to create keyboard event.".to_string());
            }
            if flags != 0 {
                CGEventSetFlags(down, flags);
                CGEventSetFlags(up, flags);
            }
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            thread::sleep(Duration::from_millis(12));
            CGEventPost(K_CG_HID_EVENT_TAP, up);
            CFRelease(down);
            CFRelease(up);
        }
        Ok(())
    }

    fn paste_text_via_clipboard(
        text: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<(), String> {
        require_accessibility_permission()?;
        check_cancelled(cancel)?;

        // Snapshot current text clipboard so we can restore it afterwards.
        let prev_clipboard = Command::new("/usr/bin/pbpaste")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout);

        let mut child = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to invoke pbcopy: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("Failed to write to pbcopy: {e}"))?;
        }
        let status = child
            .wait()
            .map_err(|e| format!("Failed waiting for pbcopy: {e}"))?;
        if !status.success() {
            return Err("pbcopy exited with non-zero status.".to_string());
        }

        sleep_cancellable(30, cancel)?;
        // Cmd+V (keycode 0x09 = 'v')
        post_key_event(
            0x09,
            KeyModifiers {
                command: true,
                ..KeyModifiers::NONE
            },
        )?;
        sleep_cancellable(60, cancel)?;

        if let Some(prev) = prev_clipboard {
            if let Ok(mut restore) = Command::new("/usr/bin/pbcopy")
                .stdin(Stdio::piped())
                .spawn()
            {
                if let Some(mut stdin) = restore.stdin.take() {
                    let _ = stdin.write_all(&prev);
                }
                let _ = restore.wait();
            }
        }
        Ok(())
    }

    /// Tiny 3x5 bitmap font for digits `0`–`9` used by the optional coordinate grid overlay.
    const DIGIT_FONT: [[u8; 5]; 10] = [
        [0b111, 0b101, 0b101, 0b101, 0b111], // 0
        [0b010, 0b110, 0b010, 0b010, 0b111], // 1
        [0b111, 0b001, 0b111, 0b100, 0b111], // 2
        [0b111, 0b001, 0b111, 0b001, 0b111], // 3
        [0b101, 0b101, 0b111, 0b001, 0b001], // 4
        [0b111, 0b100, 0b111, 0b001, 0b111], // 5
        [0b111, 0b100, 0b111, 0b101, 0b111], // 6
        [0b111, 0b001, 0b001, 0b001, 0b001], // 7
        [0b111, 0b101, 0b111, 0b101, 0b111], // 8
        [0b111, 0b101, 0b111, 0b001, 0b111], // 9
    ];

    fn draw_pixel(buf: &mut [u8], w: usize, h: usize, x: usize, y: usize, rgba: [u8; 4]) {
        if x >= w || y >= h {
            return;
        }
        let idx = (y * w + x) * 4;
        let alpha = rgba[3] as u32;
        let inv = 255 - alpha;
        buf[idx] = ((rgba[0] as u32 * alpha + buf[idx] as u32 * inv) / 255) as u8;
        buf[idx + 1] = ((rgba[1] as u32 * alpha + buf[idx + 1] as u32 * inv) / 255) as u8;
        buf[idx + 2] = ((rgba[2] as u32 * alpha + buf[idx + 2] as u32 * inv) / 255) as u8;
        buf[idx + 3] = 255;
    }

    fn draw_number_label(buf: &mut [u8], w: usize, h: usize, x0: usize, y0: usize, n: usize) {
        let s = n.to_string();
        let pad_w = s.len() * 8 + 4;
        let pad_h = 13;
        for dy in 0..pad_h {
            for dx in 0..pad_w {
                draw_pixel(buf, w, h, x0 + dx, y0 + dy, [20, 20, 28, 190]);
            }
        }
        for (ci, ch) in s.bytes().enumerate() {
            if !(b'0'..=b'9').contains(&ch) {
                continue;
            }
            let glyph = DIGIT_FONT[(ch - b'0') as usize];
            let gx0 = x0 + 2 + ci * 8;
            let gy0 = y0 + 2;
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..3 {
                    if (bits >> (2 - col)) & 1 == 1 {
                        // 2x2 pixel scale for crisp legibility
                        for sy in 0..2 {
                            for sx in 0..2 {
                                draw_pixel(
                                    buf,
                                    w,
                                    h,
                                    gx0 + col * 2 + sx,
                                    gy0 + row * 2 + sy,
                                    [255, 220, 70, 240],
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Draws a 100-unit coordinate grid & ruler labels onto an image file in place using CoreGraphics/ImageIO.
    fn overlay_coordinate_grid(
        path: &Path,
        format: ImageOutputFormat,
        step: usize,
    ) -> std::result::Result<(), String> {
        unsafe {
            let cf_path = cf_string_from_str(&path.to_string_lossy());
            let url = CFURLCreateWithFileSystemPath(
                std::ptr::null(),
                cf_path,
                K_CF_URL_POSIX_PATH_STYLE,
                0,
            );
            CFRelease(cf_path);
            if url.is_null() {
                return Err("Failed to create CFURL for grid overlay.".to_string());
            }

            let src = CGImageSourceCreateWithURL(url, std::ptr::null());
            if src.is_null() {
                CFRelease(url);
                return Err("ImageIO failed to open screenshot for grid overlay.".to_string());
            }
            let img = CGImageSourceCreateImageAtIndex(src, 0, std::ptr::null());
            CFRelease(src);
            if img.is_null() {
                CFRelease(url);
                return Err("ImageIO failed to decode screenshot for grid overlay.".to_string());
            }

            let w = CGImageGetWidth(img);
            let h = CGImageGetHeight(img);
            let bytes_per_row = w * 4;
            let mut pixels = vec![0u8; bytes_per_row * h];
            let cs = CGColorSpaceCreateDeviceRGB();
            let ctx = CGBitmapContextCreate(
                pixels.as_mut_ptr().cast::<c_void>(),
                w,
                h,
                8,
                bytes_per_row,
                cs,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_BITMAP_BYTE_ORDER_32_BIG,
            );
            if ctx.is_null() {
                CGColorSpaceRelease(cs);
                CGImageRelease(img);
                CFRelease(url);
                return Err("CoreGraphics failed to allocate bitmap context.".to_string());
            }

            CGContextDrawImage(
                ctx,
                CGRect {
                    origin: CGPoint { x: 0.0, y: 0.0 },
                    size: CGSize {
                        width: w as f64,
                        height: h as f64,
                    },
                },
                img,
            );
            CGImageRelease(img);

            // Draw subtle gridlines every `step` pixels + labels along top & left edges
            let line_rgba = [255, 90, 90, 95];
            let mut x = step;
            while x < w {
                for y in 0..h {
                    draw_pixel(&mut pixels, w, h, x, y, line_rgba);
                }
                draw_number_label(&mut pixels, w, h, x + 2, 2, x);
                x += step;
            }
            let mut y = step;
            while y < h {
                for gx in 0..w {
                    draw_pixel(&mut pixels, w, h, gx, y, line_rgba);
                }
                draw_number_label(&mut pixels, w, h, 2, y + 2, y);
                y += step;
            }

            let out_img = CGBitmapContextCreateImage(ctx);
            CGContextRelease(ctx);
            CGColorSpaceRelease(cs);
            if out_img.is_null() {
                CFRelease(url);
                return Err("CoreGraphics failed to finalize grid image.".to_string());
            }

            let uti = match format {
                ImageOutputFormat::Png => cf_string_from_str("public.png"),
                ImageOutputFormat::Jpeg => cf_string_from_str("public.jpeg"),
            };
            let dest = CGImageDestinationCreateWithURL(url, uti, 1, std::ptr::null());
            CFRelease(uti);
            CFRelease(url);
            if dest.is_null() {
                CGImageRelease(out_img);
                return Err("ImageIO failed to create output destination for grid.".to_string());
            }
            CGImageDestinationAddImage(dest, out_img, std::ptr::null());
            let finalized = CGImageDestinationFinalize(dest);
            CFRelease(dest);
            CGImageRelease(out_img);
            if !finalized {
                return Err("ImageIO failed to write grid screenshot.".to_string());
            }
            Ok(())
        }
    }

    fn focus_window_macos(
        window_id: Option<u32>,
        pid: Option<i32>,
        app_name: Option<String>,
        window_title: Option<String>,
        allowed_apps: &[String],
    ) -> std::result::Result<Value, String> {
        let windows = list_visible_windows()?;
        let matched = match_window(
            &windows,
            window_id,
            pid,
            app_name.as_deref(),
            window_title.as_deref(),
        )
        .cloned();

        let target_pid = matched.as_ref().map(|w| w.pid).or(pid);
        let target_app = matched
            .as_ref()
            .map(|w| w.app_name.clone())
            .or(app_name.clone());

        if let Some(ref app) = target_app {
            enforce_app_allowlist(app, allowed_apps)?;
        } else if !allowed_apps.is_empty() {
            return Err(
                "No visible window matched the provided focus_window selectors within the space's allowed apps."
                    .to_string(),
            );
        }

        if target_pid.is_none() && target_app.is_none() {
            return Err(
                "No visible window matched the provided focus_window selectors.".to_string(),
            );
        }

        // Native AppKit NSRunningApplication activation (no AppleEvents/osascript prompt!).
        let mut focused = false;
        if let Some(p) = target_pid {
            if activate_app_by_pid_native(p) {
                focused = true;
                if let Some(ref title) = window_title {
                    raise_window_by_title_ax(p, title);
                } else if let Some(ref m) = matched {
                    if !m.title.is_empty() {
                        raise_window_by_title_ax(p, &m.title);
                    }
                }
            }
        }

        // Fallback if only app_name was provided and no visible window was found
        if !focused {
            if let Some(ref app) = target_app {
                let status = Command::new("/usr/bin/open")
                    .args(["-a", app])
                    .status()
                    .map_err(|e| format!("Failed to launch /usr/bin/open: {e}"))?;
                focused = status.success();
            }
        }

        if !focused {
            return Err(format!(
                "Failed to focus target window (pid={:?}, app_name={:?}).",
                target_pid, target_app
            ));
        }

        Ok(json!({
            "ok": true,
            "action": "focus_window",
            "focused": matched.map(|w| json!(w)).unwrap_or_else(|| json!({
                "pid": target_pid,
                "app_name": target_app,
            })),
        }))
    }

    fn capture_screenshot_macos(
        window_id: Option<u32>,
        pid: Option<i32>,
        region: Option<WindowBounds>,
        include_image: bool,
        format: ImageOutputFormat,
        scale_to_logical: bool,
        max_width: Option<u32>,
        grid: bool,
        allowed_apps: &[String],
    ) -> std::result::Result<Vec<ContentBlock>, String> {
        require_screen_recording_permission()?;

        let (resolved_window_id, logical_size) = match (window_id, pid, region) {
            (Some(id), _, _) => {
                let win = lookup_window(id)?;
                enforce_app_allowlist(&win.app_name, allowed_apps)?;
                (Some(win.window_id), (win.bounds.width, win.bounds.height))
            }
            (None, Some(target_pid), _) => {
                let windows = list_visible_windows()?;
                let win = windows
                    .into_iter()
                    .find(|w| w.pid == target_pid)
                    .ok_or_else(|| {
                        format!(
                            "No visible window found for pid={target_pid}. Use list_windows to inspect available windows."
                        )
                    })?;
                enforce_app_allowlist(&win.app_name, allowed_apps)?;
                (Some(win.window_id), (win.bounds.width, win.bounds.height))
            }
            (None, None, Some(r)) => (None, (r.width, r.height)),
            (None, None, None) => {
                let main_rect = unsafe { CGDisplayBounds(CGMainDisplayID()) };
                (None, (main_rect.size.width, main_rect.size.height))
            }
        };

        let out_path = screenshot_output_path(format)?;
        // Always capture as PNG first (lossless), then scale/convert via `sips` if needed.
        let capture_path = if format == ImageOutputFormat::Png {
            out_path.clone()
        } else {
            out_path.with_extension("tmp.png")
        };

        let mut cmd = Command::new("/usr/sbin/screencapture");
        cmd.args(["-x", "-t", "png"]);
        if let Some(wid) = resolved_window_id {
            // `-o` omits the transparent macOS drop shadow so (0, 0) aligns 1:1 with WindowBounds!
            cmd.args(["-o", "-l", &wid.to_string()]);
        } else if let Some(r) = region {
            cmd.args([
                "-R",
                &format!(
                    "{},{},{},{}",
                    r.x.round() as i64,
                    r.y.round() as i64,
                    r.width.round() as i64,
                    r.height.round() as i64
                ),
            ]);
        }
        cmd.arg(&capture_path);

        let output = cmd
            .output()
            .map_err(|e| format!("Failed to invoke /usr/sbin/screencapture: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "screencapture failed (status {}): {}. Ensure macOS Screen Recording permission is granted in System Settings → Privacy & Security → Screen & System Audio Recording.",
                output.status, stderr
            ));
        }

        let raw_bytes = std::fs::read(&capture_path).map_err(|e| {
            format!(
                "Screenshot file was not created at {}: {e}",
                capture_path.display()
            )
        })?;
        if raw_bytes.is_empty() {
            return Err("screencapture produced an empty file.".to_string());
        }

        let (raw_w, raw_h) = parse_image_dimensions(&raw_bytes).unwrap_or((0, 0));

        // Compute target output width:
        // - If `scale_to_logical` is true and raw image is Retina (> logical width), downscale to 1x logical width.
        // - If `max_width` is specified, further cap width to `max_width`.
        let mut target_w = raw_w;
        if scale_to_logical && logical_size.0 > 1.0 && raw_w > logical_size.0.round() as u32 {
            target_w = logical_size.0.round() as u32;
        }
        if let Some(mw) = max_width {
            if target_w > mw {
                target_w = mw;
            }
        }

        let needs_resize = target_w > 0 && target_w < raw_w;
        let needs_convert = format == ImageOutputFormat::Jpeg;
        if needs_resize || needs_convert {
            let mut sips = Command::new("/usr/bin/sips");
            if needs_resize {
                sips.args(["--resampleWidth", &target_w.to_string()]);
            }
            if needs_convert {
                sips.args(["-s", "format", "jpeg", "-s", "formatOptions", "80"]);
            }
            sips.arg(&capture_path).args(["--out"]).arg(&out_path);
            let sips_out = sips
                .output()
                .map_err(|e| format!("Failed to invoke /usr/bin/sips: {e}"))?;
            if capture_path != out_path {
                let _ = std::fs::remove_file(&capture_path);
            }
            if !sips_out.status.success() {
                let stderr = String::from_utf8_lossy(&sips_out.stderr).trim().to_string();
                return Err(format!("sips image processing failed: {stderr}"));
            }
        }

        if grid {
            overlay_coordinate_grid(&out_path, format, 100)?;
        }

        let final_bytes = std::fs::read(&out_path).map_err(|e| {
            format!(
                "Failed to read final screenshot at {}: {e}",
                out_path.display()
            )
        })?;
        let (width, height) = parse_image_dimensions(&final_bytes).unwrap_or((raw_w, raw_h));
        let scale_x = if width > 0 && logical_size.0 > 0.0 {
            ((logical_size.0 / width as f64) * 1000.0).round() / 1000.0
        } else {
            1.0
        };
        let scale_y = if height > 0 && logical_size.1 > 0.0 {
            ((logical_size.1 / height as f64) * 1000.0).round() / 1000.0
        } else {
            1.0
        };

        let meta = json!({
            "ok": true,
            "path": out_path.to_string_lossy(),
            "media_type": format.media_type(),
            "width": width,
            "height": height,
            "logical_width": logical_size.0.round() as u32,
            "logical_height": logical_size.1.round() as u32,
            "scale_x": scale_x,
            "scale_y": scale_y,
            "bytes": final_bytes.len(),
            "window_id": resolved_window_id,
            "region": region,
            "grid": grid,
        });

        let mut blocks = vec![ContentBlock::Text {
            text: serde_json::to_string_pretty(&meta).unwrap_or_default(),
        }];
        if include_image {
            let attachment = ImageAttachment::from_file(&out_path)
                .map_err(|e| format!("Failed to load screenshot attachment: {e}"))?;
            blocks.push(ContentBlock::Image(attachment));
        }
        Ok(blocks)
    }

    fn maybe_append_post_screenshot(
        mut summary: Value,
        post: Option<PostActionScreenshot>,
        allowed_apps: &[String],
        cancel: &CancellationToken,
    ) -> std::result::Result<Vec<ContentBlock>, String> {
        let Some(cfg) = post else {
            return Ok(vec![ContentBlock::Text {
                text: serde_json::to_string_pretty(&summary).unwrap_or_default(),
            }]);
        };
        sleep_cancellable(cfg.settle_ms, cancel)?;
        let shot_blocks = capture_screenshot_macos(
            cfg.window_id,
            None,
            None,
            true,
            cfg.format,
            true,
            None,
            cfg.grid,
            allowed_apps,
        )?;
        let mut out_blocks = Vec::new();
        for b in shot_blocks {
            match b {
                ContentBlock::Text { text } => {
                    if let Ok(shot_meta) = serde_json::from_str::<Value>(&text) {
                        if let Some(obj) = summary.as_object_mut() {
                            obj.insert("screenshot".to_string(), shot_meta);
                        }
                    }
                }
                ContentBlock::Image(img) => out_blocks.push(ContentBlock::Image(img)),
                _ => {}
            }
        }
        out_blocks.insert(
            0,
            ContentBlock::Text {
                text: serde_json::to_string_pretty(&summary).unwrap_or_default(),
            },
        );
        Ok(out_blocks)
    }

    fn ax_copy_string(el: AXUIElementRef, attr: CFStringRef) -> Option<String> {
        unsafe {
            let mut val: CFTypeRef = std::ptr::null();
            if AXUIElementCopyAttributeValue(el, attr, &mut val) != 0 || val.is_null() {
                return None;
            }
            let out = if CFGetTypeID(val) == CFStringGetTypeID() {
                cf_string_to_rust(val)
            } else {
                None
            };
            CFRelease(val);
            out
        }
    }

    fn ax_copy_bool(el: AXUIElementRef, attr: CFStringRef) -> Option<bool> {
        unsafe {
            let mut val: CFTypeRef = std::ptr::null();
            if AXUIElementCopyAttributeValue(el, attr, &mut val) != 0 || val.is_null() {
                return None;
            }
            let out = if CFGetTypeID(val) == CFBooleanGetTypeID() {
                Some(CFBooleanGetValue(val) != 0)
            } else {
                None
            };
            CFRelease(val);
            out
        }
    }

    fn ax_copy_bounds(
        el: AXUIElementRef,
        k_pos: CFStringRef,
        k_size: CFStringRef,
    ) -> Option<WindowBounds> {
        unsafe {
            let mut pos_ref: CFTypeRef = std::ptr::null();
            let mut size_ref: CFTypeRef = std::ptr::null();
            if AXUIElementCopyAttributeValue(el, k_pos, &mut pos_ref) != 0 || pos_ref.is_null() {
                return None;
            }
            if AXUIElementCopyAttributeValue(el, k_size, &mut size_ref) != 0 || size_ref.is_null() {
                CFRelease(pos_ref);
                return None;
            }
            let mut pt = CGPoint::default();
            let mut sz = CGSize::default();
            let ok_p = AXValueGetValue(
                pos_ref,
                K_AX_VALUE_CGPOINT_TYPE,
                (&mut pt as *mut CGPoint).cast::<c_void>(),
            );
            let ok_s = AXValueGetValue(
                size_ref,
                K_AX_VALUE_CGSIZE_TYPE,
                (&mut sz as *mut CGSize).cast::<c_void>(),
            );
            CFRelease(pos_ref);
            CFRelease(size_ref);
            if ok_p && ok_s && sz.width > 0.0 && sz.height > 0.0 {
                Some(WindowBounds {
                    x: pt.x,
                    y: pt.y,
                    width: sz.width,
                    height: sz.height,
                })
            } else {
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_ax_elements(
        el: AXUIElementRef,
        depth: usize,
        max_depth: usize,
        max_elements: usize,
        out: &mut Vec<Value>,
        k_role: CFStringRef,
        k_title: CFStringRef,
        k_desc: CFStringRef,
        k_val: CFStringRef,
        k_enabled: CFStringRef,
        k_pos: CFStringRef,
        k_size: CFStringRef,
        k_children: CFStringRef,
    ) {
        if out.len() >= max_elements || depth > max_depth || el.is_null() {
            return;
        }
        let role = ax_copy_string(el, k_role).unwrap_or_default();
        let title = ax_copy_string(el, k_title).filter(|s| !s.is_empty());
        let description = ax_copy_string(el, k_desc).filter(|s| !s.is_empty());
        let value = ax_copy_string(el, k_val)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.chars().count() > 120 {
                    format!("{}…", s.chars().take(120).collect::<String>())
                } else {
                    s
                }
            });
        let enabled = ax_copy_bool(el, k_enabled);
        let bounds = ax_copy_bounds(el, k_pos, k_size);

        if !role.is_empty() && (title.is_some() || description.is_some() || value.is_some() || bounds.is_some()) {
            let mut obj = serde_json::Map::new();
            obj.insert("depth".to_string(), json!(depth));
            obj.insert("role".to_string(), json!(role));
            if let Some(t) = title {
                obj.insert("title".to_string(), json!(t));
            }
            if let Some(d) = description {
                obj.insert("description".to_string(), json!(d));
            }
            if let Some(v) = value {
                obj.insert("value".to_string(), json!(v));
            }
            if let Some(e) = enabled {
                obj.insert("enabled".to_string(), json!(e));
            }
            if let Some(b) = bounds {
                obj.insert("bounds".to_string(), json!(b));
            }
            out.push(Value::Object(obj));
        }

        if depth == max_depth || out.len() >= max_elements {
            return;
        }

        unsafe {
            let mut children_ref: CFTypeRef = std::ptr::null();
            if AXUIElementCopyAttributeValue(el, k_children, &mut children_ref) == 0
                && !children_ref.is_null()
                && CFGetTypeID(children_ref) == CFArrayGetTypeID()
            {
                let count = CFArrayGetCount(children_ref);
                for i in 0..count {
                    if out.len() >= max_elements {
                        break;
                    }
                    let child = CFArrayGetValueAtIndex(children_ref, i);
                    collect_ax_elements(
                        child,
                        depth + 1,
                        max_depth,
                        max_elements,
                        out,
                        k_role,
                        k_title,
                        k_desc,
                        k_val,
                        k_enabled,
                        k_pos,
                        k_size,
                        k_children,
                    );
                }
                CFRelease(children_ref);
            }
        }
    }

    fn inspect_ui_macos(
        window_id: Option<u32>,
        pid: Option<i32>,
        app_name: Option<String>,
        max_depth: usize,
        max_elements: usize,
        allowed_apps: &[String],
    ) -> std::result::Result<Vec<ContentBlock>, String> {
        require_accessibility_permission()?;

        let (target_pid, target_app) = if let Some(wid) = window_id {
            let win = lookup_window(wid)?;
            (win.pid, win.app_name)
        } else if let Some(p) = pid {
            let windows = list_visible_windows()?;
            let name = windows
                .into_iter()
                .find(|w| w.pid == p)
                .map(|w| w.app_name)
                .unwrap_or_default();
            (p, name)
        } else if let Some(ref name) = app_name {
            let windows = list_visible_windows()?;
            let win = match_window(&windows, None, None, Some(name), None).ok_or_else(|| {
                format!("No visible window matched app_name '{name}' for inspect_ui.")
            })?;
            (win.pid, win.app_name.clone())
        } else {
            frontmost_application().ok_or_else(|| {
                "Could not determine frontmost application for inspect_ui.".to_string()
            })?
        };

        enforce_app_allowlist(&target_app, allowed_apps)?;

        let mut elements = Vec::new();
        unsafe {
            let app_el = AXUIElementCreateApplication(target_pid);
            if app_el.is_null() {
                return Err(format!(
                    "Failed to create AXUIElement for pid={target_pid}."
                ));
            }
            let k_role = cf_string_from_str("AXRole");
            let k_title = cf_string_from_str("AXTitle");
            let k_desc = cf_string_from_str("AXDescription");
            let k_val = cf_string_from_str("AXValue");
            let k_enabled = cf_string_from_str("AXEnabled");
            let k_pos = cf_string_from_str("AXPosition");
            let k_size = cf_string_from_str("AXSize");
            let k_children = cf_string_from_str("AXChildren");

            collect_ax_elements(
                app_el,
                0,
                max_depth,
                max_elements,
                &mut elements,
                k_role,
                k_title,
                k_desc,
                k_val,
                k_enabled,
                k_pos,
                k_size,
                k_children,
            );

            CFRelease(k_role);
            CFRelease(k_title);
            CFRelease(k_desc);
            CFRelease(k_val);
            CFRelease(k_enabled);
            CFRelease(k_pos);
            CFRelease(k_size);
            CFRelease(k_children);
            CFRelease(app_el);
        }

        let payload = json!({
            "ok": true,
            "action": "inspect_ui",
            "pid": target_pid,
            "app_name": target_app,
            "count": elements.len(),
            "truncated": elements.len() >= max_elements,
            "elements": elements,
        });
        Ok(vec![ContentBlock::Text {
            text: serde_json::to_string_pretty(&payload).unwrap_or_default(),
        }])
    }

    pub fn execute_action(
        action: ComputerControlAction,
        allowed_apps: &[String],
        cancel: &CancellationToken,
    ) -> std::result::Result<Vec<ContentBlock>, String> {
        check_cancelled(cancel)?;
        match action {
            ComputerControlAction::ListWindows => {
                let mut windows = list_visible_windows()?;
                if !allowed_apps.is_empty() {
                    windows.retain(|w| is_app_allowed(&w.app_name, allowed_apps));
                }
                let screen_recording_granted = unsafe { CGPreflightScreenCaptureAccess() };
                let accessibility_granted = unsafe { AXIsProcessTrusted() };
                let payload = json!({
                    "ok": true,
                    "count": windows.len(),
                    "allowed_apps": allowed_apps,
                    "permissions": {
                        "screen_recording": screen_recording_granted,
                        "accessibility": accessibility_granted,
                    },
                    "windows": windows,
                });
                Ok(vec![ContentBlock::Text {
                    text: serde_json::to_string_pretty(&payload).unwrap_or_default(),
                }])
            }
            ComputerControlAction::ScreenInfo => {
                let (displays, (cx, cy)) = get_screen_info()?;
                let frontmost = frontmost_application().map(|(p, n)| json!({"pid": p, "app_name": n}));
                let payload = json!({
                    "ok": true,
                    "action": "screen_info",
                    "cursor": { "x": cx, "y": cy },
                    "frontmost_app": frontmost,
                    "displays": displays,
                });
                Ok(vec![ContentBlock::Text {
                    text: serde_json::to_string_pretty(&payload).unwrap_or_default(),
                }])
            }
            ComputerControlAction::InspectUi {
                window_id,
                pid,
                app_name,
                max_depth,
                max_elements,
            } => inspect_ui_macos(
                window_id,
                pid,
                app_name,
                max_depth,
                max_elements,
                allowed_apps,
            ),
            ComputerControlAction::FocusWindow {
                window_id,
                pid,
                app_name,
                window_title,
                screenshot_after,
            } => {
                let summary =
                    focus_window_macos(window_id, pid, app_name, window_title, allowed_apps)?;
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::Screenshot {
                window_id,
                pid,
                region,
                include_image,
                format,
                scale_to_logical,
                max_width,
                grid,
            } => capture_screenshot_macos(
                window_id,
                pid,
                region,
                include_image,
                format,
                scale_to_logical,
                max_width,
                grid,
                allowed_apps,
            ),
            ComputerControlAction::Move { x, y, window_id } => {
                require_accessibility_permission()?;
                let pt = resolve_target_point(x, y, window_id, allowed_apps)?;
                post_mouse_event(
                    K_CG_EVENT_MOUSE_MOVED,
                    pt,
                    K_CG_MOUSE_BUTTON_LEFT,
                    None,
                    KeyModifiers::NONE,
                )?;
                Ok(vec![ContentBlock::Text {
                    text: serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "action": "move",
                        "screen_x": pt.x,
                        "screen_y": pt.y,
                    }))
                    .unwrap_or_default(),
                }])
            }
            ComputerControlAction::Click {
                x,
                y,
                window_id,
                modifiers,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                let pt = resolve_target_point(x, y, window_id, allowed_apps)?;
                post_mouse_event(
                    K_CG_EVENT_MOUSE_MOVED,
                    pt,
                    K_CG_MOUSE_BUTTON_LEFT,
                    None,
                    KeyModifiers::NONE,
                )?;
                sleep_cancellable(10, cancel)?;
                post_mouse_event(
                    K_CG_EVENT_LEFT_MOUSE_DOWN,
                    pt,
                    K_CG_MOUSE_BUTTON_LEFT,
                    Some(1),
                    modifiers,
                )?;
                sleep_cancellable(15, cancel)?;
                post_mouse_event(
                    K_CG_EVENT_LEFT_MOUSE_UP,
                    pt,
                    K_CG_MOUSE_BUTTON_LEFT,
                    Some(1),
                    modifiers,
                )?;
                let summary = json!({
                    "ok": true,
                    "action": "click",
                    "screen_x": pt.x,
                    "screen_y": pt.y,
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::DoubleClick {
                x,
                y,
                window_id,
                modifiers,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                let pt = resolve_target_point(x, y, window_id, allowed_apps)?;
                post_mouse_event(
                    K_CG_EVENT_MOUSE_MOVED,
                    pt,
                    K_CG_MOUSE_BUTTON_LEFT,
                    None,
                    KeyModifiers::NONE,
                )?;
                sleep_cancellable(10, cancel)?;
                for click_state in [1i64, 2i64] {
                    post_mouse_event(
                        K_CG_EVENT_LEFT_MOUSE_DOWN,
                        pt,
                        K_CG_MOUSE_BUTTON_LEFT,
                        Some(click_state),
                        modifiers,
                    )?;
                    sleep_cancellable(15, cancel)?;
                    post_mouse_event(
                        K_CG_EVENT_LEFT_MOUSE_UP,
                        pt,
                        K_CG_MOUSE_BUTTON_LEFT,
                        Some(click_state),
                        modifiers,
                    )?;
                    sleep_cancellable(25, cancel)?;
                }
                let summary = json!({
                    "ok": true,
                    "action": "double_click",
                    "screen_x": pt.x,
                    "screen_y": pt.y,
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::TripleClick {
                x,
                y,
                window_id,
                modifiers,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                let pt = resolve_target_point(x, y, window_id, allowed_apps)?;
                post_mouse_event(
                    K_CG_EVENT_MOUSE_MOVED,
                    pt,
                    K_CG_MOUSE_BUTTON_LEFT,
                    None,
                    KeyModifiers::NONE,
                )?;
                sleep_cancellable(10, cancel)?;
                for click_state in [1i64, 2i64, 3i64] {
                    post_mouse_event(
                        K_CG_EVENT_LEFT_MOUSE_DOWN,
                        pt,
                        K_CG_MOUSE_BUTTON_LEFT,
                        Some(click_state),
                        modifiers,
                    )?;
                    sleep_cancellable(15, cancel)?;
                    post_mouse_event(
                        K_CG_EVENT_LEFT_MOUSE_UP,
                        pt,
                        K_CG_MOUSE_BUTTON_LEFT,
                        Some(click_state),
                        modifiers,
                    )?;
                    sleep_cancellable(20, cancel)?;
                }
                let summary = json!({
                    "ok": true,
                    "action": "triple_click",
                    "screen_x": pt.x,
                    "screen_y": pt.y,
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::RightClick {
                x,
                y,
                window_id,
                modifiers,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                let pt = resolve_target_point(x, y, window_id, allowed_apps)?;
                post_mouse_event(
                    K_CG_EVENT_MOUSE_MOVED,
                    pt,
                    K_CG_MOUSE_BUTTON_RIGHT,
                    None,
                    KeyModifiers::NONE,
                )?;
                sleep_cancellable(10, cancel)?;
                post_mouse_event(
                    K_CG_EVENT_RIGHT_MOUSE_DOWN,
                    pt,
                    K_CG_MOUSE_BUTTON_RIGHT,
                    Some(1),
                    modifiers,
                )?;
                sleep_cancellable(15, cancel)?;
                post_mouse_event(
                    K_CG_EVENT_RIGHT_MOUSE_UP,
                    pt,
                    K_CG_MOUSE_BUTTON_RIGHT,
                    Some(1),
                    modifiers,
                )?;
                let summary = json!({
                    "ok": true,
                    "action": "right_click",
                    "screen_x": pt.x,
                    "screen_y": pt.y,
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                window_id,
                steps,
                duration_ms,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                let start = resolve_target_point(from_x, from_y, window_id, allowed_apps)?;
                let end = resolve_target_point(to_x, to_y, window_id, allowed_apps)?;
                post_mouse_event(
                    K_CG_EVENT_MOUSE_MOVED,
                    start,
                    K_CG_MOUSE_BUTTON_LEFT,
                    None,
                    KeyModifiers::NONE,
                )?;
                sleep_cancellable(15, cancel)?;
                post_mouse_event(
                    K_CG_EVENT_LEFT_MOUSE_DOWN,
                    start,
                    K_CG_MOUSE_BUTTON_LEFT,
                    Some(1),
                    KeyModifiers::NONE,
                )?;
                let step_delay = (duration_ms / steps.max(1) as u64).max(5);
                for i in 1..=steps {
                    check_cancelled(cancel)?;
                    let t = i as f64 / steps as f64;
                    let cur = CGPoint {
                        x: start.x + (end.x - start.x) * t,
                        y: start.y + (end.y - start.y) * t,
                    };
                    post_mouse_event(
                        K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                        cur,
                        K_CG_MOUSE_BUTTON_LEFT,
                        None,
                        KeyModifiers::NONE,
                    )?;
                    sleep_cancellable(step_delay, cancel)?;
                }
                post_mouse_event(
                    K_CG_EVENT_LEFT_MOUSE_UP,
                    end,
                    K_CG_MOUSE_BUTTON_LEFT,
                    Some(1),
                    KeyModifiers::NONE,
                )?;
                let summary = json!({
                    "ok": true,
                    "action": "drag",
                    "from": { "x": start.x, "y": start.y },
                    "to": { "x": end.x, "y": end.y },
                    "steps": steps,
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::Scroll {
                x,
                y,
                window_id,
                delta_x,
                delta_y,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                let moved_pt = if let (Some(px), Some(py)) = (x, y) {
                    let pt = resolve_target_point(px, py, window_id, allowed_apps)?;
                    post_mouse_event(
                        K_CG_EVENT_MOUSE_MOVED,
                        pt,
                        K_CG_MOUSE_BUTTON_LEFT,
                        None,
                        KeyModifiers::NONE,
                    )?;
                    sleep_cancellable(10, cancel)?;
                    Some(pt)
                } else {
                    enforce_frontmost_allowlist(allowed_apps)?;
                    None
                };
                unsafe {
                    let ev = CGEventCreateScrollWheelEvent2(
                        std::ptr::null(),
                        K_CG_SCROLL_EVENT_UNIT_PIXEL,
                        2,
                        delta_y,
                        delta_x,
                        0,
                    );
                    if ev.is_null() {
                        return Err("CoreGraphics failed to create scroll event.".to_string());
                    }
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev);
                }
                let summary = json!({
                    "ok": true,
                    "action": "scroll",
                    "delta_x": delta_x,
                    "delta_y": delta_y,
                    "screen_x": moved_pt.map(|p| p.x),
                    "screen_y": moved_pt.map(|p| p.y),
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::TypeText {
                text,
                use_clipboard,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                enforce_frontmost_allowlist(allowed_apps)?;
                if use_clipboard {
                    paste_text_via_clipboard(&text, cancel)?;
                } else {
                    for seg in split_text_for_typing(&text) {
                        check_cancelled(cancel)?;
                        match seg {
                            TextSegment::Return => post_key_event(0x24, KeyModifiers::NONE)?,
                            TextSegment::Tab => post_key_event(0x30, KeyModifiers::NONE)?,
                            TextSegment::Text(piece) => {
                                let utf16: Vec<u16> = piece.encode_utf16().collect();
                                for chunk in utf16.chunks(16) {
                                    check_cancelled(cancel)?;
                                    unsafe {
                                        let down =
                                            CGEventCreateKeyboardEvent(std::ptr::null(), 0, true);
                                        let up =
                                            CGEventCreateKeyboardEvent(std::ptr::null(), 0, false);
                                        if down.is_null() || up.is_null() {
                                            if !down.is_null() {
                                                CFRelease(down);
                                            }
                                            if !up.is_null() {
                                                CFRelease(up);
                                            }
                                            return Err(
                                                "CoreGraphics failed to create keyboard event."
                                                    .to_string(),
                                            );
                                        }
                                        CGEventKeyboardSetUnicodeString(
                                            down,
                                            chunk.len(),
                                            chunk.as_ptr(),
                                        );
                                        CGEventKeyboardSetUnicodeString(
                                            up,
                                            chunk.len(),
                                            chunk.as_ptr(),
                                        );
                                        CGEventPost(K_CG_HID_EVENT_TAP, down);
                                        thread::sleep(Duration::from_millis(5));
                                        CGEventPost(K_CG_HID_EVENT_TAP, up);
                                        CFRelease(down);
                                        CFRelease(up);
                                    }
                                    sleep_cancellable(5, cancel)?;
                                }
                            }
                        }
                    }
                }
                let summary = json!({
                    "ok": true,
                    "action": "type_text",
                    "chars": text.chars().count(),
                    "use_clipboard": use_clipboard,
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::PasteText {
                text,
                screenshot_after,
            } => {
                enforce_frontmost_allowlist(allowed_apps)?;
                paste_text_via_clipboard(&text, cancel)?;
                let summary = json!({
                    "ok": true,
                    "action": "paste_text",
                    "chars": text.chars().count(),
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::KeyPress {
                combo,
                repeat,
                screenshot_after,
            } => {
                require_accessibility_permission()?;
                enforce_frontmost_allowlist(allowed_apps)?;
                for i in 0..repeat {
                    check_cancelled(cancel)?;
                    post_key_event(combo.keycode, combo.modifiers)?;
                    if i + 1 < repeat {
                        sleep_cancellable(25, cancel)?;
                    }
                }
                let summary = json!({
                    "ok": true,
                    "action": "key_press",
                    "key": combo.key,
                    "keycode": combo.keycode,
                    "repeat": repeat,
                    "modifiers": {
                        "cmd": combo.modifiers.command,
                        "shift": combo.modifiers.shift,
                        "ctrl": combo.modifiers.control,
                        "alt": combo.modifiers.option,
                    }
                });
                maybe_append_post_screenshot(summary, screenshot_after, allowed_apps, cancel)
            }
            ComputerControlAction::Wait { ms } => {
                sleep_cancellable(ms, cancel)?;
                Ok(vec![ContentBlock::Text {
                    text: serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "action": "wait",
                        "ms": ms,
                    }))
                    .unwrap_or_default(),
                }])
            }
            ComputerControlAction::Batch { actions, delay_ms } => {
                let mut results = Vec::with_capacity(actions.len());
                let mut latest_image: Option<ImageAttachment> = None;
                for (idx, sub) in actions.into_iter().enumerate() {
                    check_cancelled(cancel)?;
                    let step_blocks = execute_action(sub, allowed_apps, cancel)
                        .map_err(|e| format!("batch step {} failed: {e}", idx + 1))?;
                    for b in step_blocks {
                        match b {
                            ContentBlock::Text { text } => {
                                let val = serde_json::from_str::<Value>(&text)
                                    .unwrap_or_else(|_| Value::String(text));
                                results.push(val);
                            }
                            ContentBlock::Image(img) => {
                                latest_image = Some(img);
                            }
                            _ => {}
                        }
                    }
                    if delay_ms > 0 {
                        sleep_cancellable(delay_ms, cancel)?;
                    }
                }
                let mut blocks = vec![ContentBlock::Text {
                    text: serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "action": "batch",
                        "steps_completed": results.len(),
                        "results": results,
                    }))
                    .unwrap_or_default(),
                }];
                if let Some(img) = latest_image {
                    blocks.push(ContentBlock::Image(img));
                }
                Ok(blocks)
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub fn check_permissions() -> ComputerControlPermissions {
        ComputerControlPermissions {
            supported: false,
            screen_recording: false,
            accessibility: false,
        }
    }

    pub fn request_permissions(_request: PermissionPromptRequest) {}

    pub fn execute_action(
        _action: ComputerControlAction,
        _allowed_apps: &[String],
        _cancel: &CancellationToken,
    ) -> std::result::Result<Vec<ContentBlock>, String> {
        Err(format!(
            "computer_control is currently supported only on macOS (current OS: {}).",
            std::env::consts::OS
        ))
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_core::{ExtensionHost, ProviderRegistry, QuestionBroker, ToolRegistry};
    use tokio::sync::broadcast;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jarvis_cc_test_{name}_{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_key_combos_and_rejects_invalid() {
        let enter = parse_key_combo("enter").unwrap();
        assert_eq!(enter.key, "enter");
        assert_eq!(enter.keycode, 0x24);
        assert_eq!(enter.modifiers, KeyModifiers::NONE);

        let cmd_k = parse_key_combo("cmd+k").unwrap();
        assert_eq!(cmd_k.key, "k");
        assert_eq!(cmd_k.keycode, 0x28);
        assert!(cmd_k.modifiers.command);
        assert!(!cmd_k.modifiers.shift);

        let cmd_shift_p = parse_key_combo("Cmd + Shift + P").unwrap();
        assert_eq!(cmd_shift_p.key, "p");
        assert!(cmd_shift_p.modifiers.command);
        assert!(cmd_shift_p.modifiers.shift);

        let ctrl_opt_left = parse_key_combo("ctrl+opt+left").unwrap();
        assert_eq!(ctrl_opt_left.key, "left");
        assert!(ctrl_opt_left.modifiers.control);
        assert!(ctrl_opt_left.modifiers.option);

        assert!(parse_key_combo("").is_err());
        assert!(parse_key_combo("cmd+").is_err());
        assert!(parse_key_combo("bogusmod+k").is_err());
        assert!(parse_key_combo("cmd+nonexistent_key").is_err());
    }

    #[test]
    fn splits_text_with_newlines_and_tabs_for_typing() {
        assert_eq!(
            split_text_for_typing("hello\nworld\r\nfoo\tbar"),
            vec![
                TextSegment::Text("hello".to_string()),
                TextSegment::Return,
                TextSegment::Text("world".to_string()),
                TextSegment::Return,
                TextSegment::Text("foo".to_string()),
                TextSegment::Tab,
                TextSegment::Text("bar".to_string()),
            ]
        );
    }

    #[test]
    fn parses_and_validates_all_actions() {
        assert_eq!(
            parse_action(&json!({"action": "list_windows"})).unwrap(),
            ComputerControlAction::ListWindows
        );
        assert_eq!(
            parse_action(&json!({"action": "screen_info"})).unwrap(),
            ComputerControlAction::ScreenInfo
        );
        assert!(matches!(
            parse_action(&json!({"action": "inspect_ui", "app_name": "Jarvis", "max_depth": 5}))
                .unwrap(),
            ComputerControlAction::InspectUi {
                max_depth: 5,
                max_elements: 120,
                ..
            }
        ));

        // focus_window requires at least one selector
        assert!(parse_action(&json!({"action": "focus_window"})).is_err());
        assert!(parse_action(&json!({"action": "focus_window", "pid": -5})).is_err());
        assert!(matches!(
            parse_action(&json!({
                "action": "focus_window",
                "app_name": "Jarvis",
                "screenshot_after": true,
                "settle_ms": 150
            }))
            .unwrap(),
            ComputerControlAction::FocusWindow {
                screenshot_after: Some(PostActionScreenshot { settle_ms: 150, .. }),
                ..
            }
        ));

        // screenshot validates format, max_width, grid, mutually exclusive targets & region
        assert!(matches!(
            parse_action(&json!({
                "action": "screenshot",
                "format": "jpeg",
                "max_width": 1280,
                "grid": true
            }))
            .unwrap(),
            ComputerControlAction::Screenshot {
                format: ImageOutputFormat::Jpeg,
                max_width: Some(1280),
                grid: true,
                scale_to_logical: true,
                ..
            }
        ));
        assert!(parse_action(&json!({"action": "screenshot", "format": "bmp"})).is_err());
        assert!(parse_action(&json!({"action": "screenshot", "max_width": 10})).is_err());
        assert!(
            parse_action(&json!({"action": "screenshot", "window_id": 10, "pid": 20})).is_err()
        );
        assert!(
            parse_action(&json!({
                "action": "screenshot",
                "region": {"x": 0, "y": 0, "width": 0, "height": 100}
            }))
            .is_err()
        );

        // click / triple_click with modifiers
        assert!(parse_action(&json!({"action": "click", "x": 10})).is_err());
        assert!(matches!(
            parse_action(&json!({
                "action": "click",
                "x": 12.5,
                "y": 34.0,
                "window_id": 42,
                "modifiers": ["cmd", "shift"]
            }))
            .unwrap(),
            ComputerControlAction::Click {
                x: 12.5,
                y: 34.0,
                window_id: Some(42),
                modifiers: KeyModifiers { command: true, shift: true, .. },
                ..
            }
        ));
        assert!(
            parse_action(&json!({"action": "triple_click", "x": 10, "y": 20})).is_ok()
        );

        // drag
        assert!(matches!(
            parse_action(&json!({
                "action": "drag",
                "from_x": 10,
                "from_y": 20,
                "to_x": 300,
                "to_y": 400,
                "steps": 20
            }))
            .unwrap(),
            ComputerControlAction::Drag { steps: 20, .. }
        ));

        // scroll
        assert!(parse_action(&json!({"action": "scroll"})).is_err());
        assert!(parse_action(&json!({"action": "scroll", "x": 10, "delta_y": -20})).is_err());
        assert!(
            parse_action(&json!({"action": "scroll", "window_id": 5, "delta_y": -20})).is_err()
        );

        // type_text & paste_text
        assert!(parse_action(&json!({"action": "type_text", "text": ""})).is_err());
        assert!(
            parse_action(&json!({"action": "paste_text", "text": "multi\nline"})).is_ok()
        );

        // key_press repeat validation
        assert!(parse_action(&json!({"action": "key_press", "key": "down", "repeat": 5})).is_ok());
        assert!(
            parse_action(&json!({"action": "key_press", "key": "down", "repeat": 0})).is_err()
        );
        assert!(
            parse_action(&json!({"action": "key_press", "key": "down", "repeat": 999})).is_err()
        );

        // wait
        assert!(parse_action(&json!({"action": "wait", "ms": 250})).is_ok());
        assert!(parse_action(&json!({"action": "wait", "ms": 0})).is_err());
        assert!(parse_action(&json!({"action": "wait", "ms": 60_000})).is_err());

        // batch (and no nested batch)
        assert!(parse_action(&json!({
            "action": "batch",
            "actions": [
                {"action": "click", "x": 10, "y": 20},
                {"action": "type_text", "text": "hi"},
                {"action": "key_press", "key": "enter"}
            ]
        }))
        .is_ok());
        assert!(parse_action(&json!({"action": "batch", "actions": []})).is_err());
        assert!(parse_action(&json!({
            "action": "batch",
            "actions": [{"action": "batch", "actions": [{"action": "list_windows"}]}]
        }))
        .is_err());

        // unknown / missing action
        assert!(parse_action(&json!({})).is_err());
        assert!(parse_action(&json!({"action": "reboot"})).is_err());
    }

    #[test]
    fn enforces_app_allowlist_matching() {
        assert!(is_app_allowed("Safari", &[]));
        let allowed = vec!["Jarvis".to_string(), "Terminal".to_string()];
        assert!(is_app_allowed("Jarvis", &allowed));
        assert!(is_app_allowed("jarvis (test)", &allowed));
        assert!(is_app_allowed("Terminal", &allowed));
        assert!(!is_app_allowed("1Password", &allowed));
        assert!(!is_app_allowed("Mail", &allowed));
    }

    #[test]
    fn resolves_window_relative_coordinates_and_matches_windows() {
        let bounds = WindowBounds {
            x: 200.0,
            y: 100.0,
            width: 800.0,
            height: 600.0,
        };
        assert_eq!(resolve_coordinates(50.0, 25.0, None), (50.0, 25.0));
        assert_eq!(resolve_coordinates(50.0, 25.0, Some(bounds)), (250.0, 125.0));

        let windows = vec![
            WindowInfo {
                window_id: 101,
                pid: 1000,
                app_name: "Jarvis".to_string(),
                title: "Jarvis — Main".to_string(),
                bounds,
            },
            WindowInfo {
                window_id: 202,
                pid: 2000,
                app_name: "Jarvis".to_string(),
                title: "Jarvis (Test Instance)".to_string(),
                bounds,
            },
        ];
        let found = match_window(&windows, None, None, Some("jarvis"), Some("test instance"));
        assert_eq!(found.map(|w| w.window_id), Some(202));
        let by_id = match_window(&windows, Some(101), None, None, None);
        assert_eq!(by_id.map(|w| w.pid), Some(1000));
    }

    #[test]
    fn parses_png_and_jpeg_dimensions() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1440u32.to_be_bytes());
        png.extend_from_slice(&900u32.to_be_bytes());
        assert_eq!(parse_image_dimensions(&png), Some((1440, 900)));

        // Minimal JPEG SOI + SOF0 segment (width=1280, height=720)
        let jpeg: Vec<u8> = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xC0, // SOF0
            0x00, 0x0B, // length = 11
            0x08, // precision
            0x02, 0xD0, // height = 720
            0x05, 0x00, // width = 1280
            0x03, 0x01, 0x11, 0x00,
        ];
        assert_eq!(parse_image_dimensions(&jpeg), Some((1280, 720)));
        assert_eq!(parse_image_dimensions(b"not an image"), None);
    }

    #[test]
    fn prunes_older_computer_control_screenshots_keeping_latest() {
        let make_shot_msg = |idx: usize| {
            Message::tool_result(ToolResult {
                tool_call_id: format!("call_{idx}"),
                tool_name: COMPUTER_CONTROL_TOOL_NAME.to_string(),
                content: vec![
                    ContentBlock::Text {
                        text: format!("{{\"path\":\"/tmp/s{idx}.png\"}}"),
                    },
                    ContentBlock::Image(ImageAttachment {
                        id: format!("img_{idx}"),
                        media_type: "image/png".to_string(),
                        data_base64: "AAAA".to_string(),
                        filename: Some(format!("s{idx}.png")),
                        source_path: None,
                    }),
                ],
                is_error: false,
            })
        };

        let mut messages: Vec<Message> = (1..=5).map(make_shot_msg).collect();
        let pruned = prune_old_computer_control_screenshots(&mut messages, 3);
        assert_eq!(pruned, 2);

        // Oldest 2 have images pruned but keep their text metadata
        for msg in &messages[0..2] {
            let ContentBlock::ToolResult(res) = &msg.content[0] else {
                panic!("expected tool result");
            };
            assert!(!res.content.iter().any(|b| matches!(b, ContentBlock::Image(_))));
            assert!(res.text_summary().contains("/tmp/s"));
        }
        // Newest 3 retain their images
        for msg in &messages[2..5] {
            let ContentBlock::ToolResult(res) = &msg.content[0] else {
                panic!("expected tool result");
            };
            assert!(res.content.iter().any(|b| matches!(b, ContentBlock::Image(_))));
        }
    }

    #[tokio::test]
    async fn gate_hook_and_tool_dynamically_enforce_per_space_permission() {
        let dir = temp_dir("gate");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Desktop QA").unwrap();
        assert!(!space.computer_control_enabled);

        let session = store
            .create_session_in_space(
                &space.id,
                None,
                Some("Test session".to_string()),
                "demo",
                "demo-model",
                dir.clone(),
            )
            .unwrap();

        let tools = ToolRegistry::new();
        let providers = ProviderRegistry::new();
        let host = ExtensionHost::new(tools, providers);
        host.register_extension(Arc::new(ComputerControlExtension::new(store.clone())))
            .unwrap();

        let hook = &host.hooks()[0];
        let tool = host.tools.get(COMPUTER_CONTROL_TOOL_NAME).unwrap();

        // 1. Disabled by default: hidden from model request & blocked on tool call + execute.
        let mut req = ModelRequest {
            model: "demo".to_string(),
            system_prompt: None,
            messages: vec![],
            tools: host.tools.definitions(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request(&session.id, &mut req).await.unwrap();
        assert!(!req.tools.iter().any(|t| t.name == COMPUTER_CONTROL_TOOL_NAME));

        let mut call = ToolCall {
            id: "c1".to_string(),
            name: COMPUTER_CONTROL_TOOL_NAME.to_string(),
            arguments: json!({"action": "list_windows"}),
            provider_meta: Default::default(),
        };
        assert!(matches!(
            hook.before_tool_call(&session.id, &mut call).await.unwrap(),
            HookAction::Block(_)
        ));

        let (tx, _) = broadcast::channel(8);
        let ctx = ToolContext {
            session_id: session.id.clone(),
            working_dir: dir.clone(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events: tx,
            subagent_executor: None,
        };
        let res = tool.execute(&call, &ctx).await.unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("disabled for this space"));

        // 2. Enable for space: visible & allowed by hook.
        store.set_space_computer_control(&space.id, true).unwrap();
        let mut req2 = ModelRequest {
            model: "demo".to_string(),
            system_prompt: None,
            messages: vec![],
            tools: host.tools.definitions(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };
        hook.before_model_request(&session.id, &mut req2).await.unwrap();
        assert!(req2.tools.iter().any(|t| t.name == COMPUTER_CONTROL_TOOL_NAME));
        assert!(matches!(
            hook.before_tool_call(&session.id, &mut call).await.unwrap(),
            HookAction::Continue
        ));

        // 3. Toggle back off: immediately revoked!
        store.set_space_computer_control(&space.id, false).unwrap();
        assert!(matches!(
            hook.before_tool_call(&session.id, &mut call).await.unwrap(),
            HookAction::Block(_)
        ));

        // 4. Non-space / unknown session & root bot session are strictly denied.
        assert!(matches!(
            hook.before_tool_call("nonexistent-session", &mut call)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));
        assert!(matches!(
            hook.before_tool_call(crate::BUILTIN_JARVIS_SESSION_ID, &mut call)
                .await
                .unwrap(),
            HookAction::Block(_)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn space_manager_bot_is_blocked_even_when_space_has_computer_control_enabled() {
        let dir = temp_dir("bot_blocked");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("CC Bot Test Space").unwrap();
        store.set_space_computer_control(&space.id, true).unwrap();

        let regular_session = store
            .create_session_in_space(
                &space.id,
                None,
                Some("Coding Session".to_string()),
                "demo",
                "demo-model",
                dir.clone(),
            )
            .unwrap();
        let space_bot = store
            .ensure_space_bot(
                &space.id,
                "demo",
                "demo-model",
                jarvis_core::ThinkingLevel::Medium,
                dir.clone(),
            )
            .unwrap();

        let tools = ToolRegistry::new();
        let providers = ProviderRegistry::new();
        let host = ExtensionHost::new(tools, providers);
        host.register_extension(Arc::new(ComputerControlExtension::new(store.clone())))
            .unwrap();

        let hook = &host.hooks()[0];
        let tool = host.tools.get(COMPUTER_CONTROL_TOOL_NAME).unwrap();

        let make_req = || ModelRequest {
            model: "demo".to_string(),
            system_prompt: None,
            messages: vec![],
            tools: host.tools.definitions(),
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            provider_options: Default::default(),
        };

        let mut call = ToolCall {
            id: "c_bot".to_string(),
            name: COMPUTER_CONTROL_TOOL_NAME.to_string(),
            arguments: json!({"action": "list_windows"}),
            provider_meta: Default::default(),
        };

        // Regular coding session in the same space HAS computer_control enabled.
        let mut regular_req = make_req();
        hook.before_model_request(&regular_session.id, &mut regular_req)
            .await
            .unwrap();
        assert!(regular_req
            .tools
            .iter()
            .any(|t| t.name == COMPUTER_CONTROL_TOOL_NAME));
        assert!(matches!(
            hook.before_tool_call(&regular_session.id, &mut call)
                .await
                .unwrap(),
            HookAction::Continue
        ));

        // Space Manager Bot session in the same space MUST NOT have computer_control in tools
        // and MUST be blocked on before_tool_call and execute.
        let mut bot_req = make_req();
        hook.before_model_request(&space_bot.session_id, &mut bot_req)
            .await
            .unwrap();
        assert!(!bot_req
            .tools
            .iter()
            .any(|t| t.name == COMPUTER_CONTROL_TOOL_NAME));

        match hook
            .before_tool_call(&space_bot.session_id, &mut call)
            .await
            .unwrap()
        {
            HookAction::Block(reason) => {
                assert!(reason.contains("Space Manager Bot"));
                assert!(reason.contains("coding session"));
            }
            other => panic!("expected HookAction::Block for space bot, got {other:?}"),
        }

        let (tx, _) = broadcast::channel(8);
        let bot_ctx = ToolContext {
            session_id: space_bot.session_id.clone(),
            working_dir: dir.clone(),
            cancel: CancellationToken::new(),
            question_broker: QuestionBroker::new(),
            events: tx,
            subagent_executor: None,
        };
        let res = tool.execute(&call, &bot_ctx).await.unwrap();
        assert!(res.is_error);
        assert!(res.text_summary().contains("Space Manager Bot"));
        assert!(res.text_summary().contains("coding session"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn permission_gate_enables_only_when_both_permissions_granted() {
        let dir = temp_dir("perm_gate_ok");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Perm Gate OK").unwrap();
        assert!(!space.computer_control_enabled);

        let mut prompt_calls = Vec::new();
        let outcome = enable_space_computer_control_with_checker(
            &store,
            &space.id,
            true,
            || ComputerControlPermissions {
                supported: true,
                screen_recording: true,
                accessibility: true,
            },
            |req| prompt_calls.push(req),
        )
        .unwrap();

        assert_eq!(
            outcome,
            EnableComputerControlOutcome::Enabled {
                permissions: ComputerControlPermissions {
                    supported: true,
                    screen_recording: true,
                    accessibility: true,
                }
            }
        );
        assert!(prompt_calls.is_empty());
        assert!(
            store
                .get_space(&space.id)
                .unwrap()
                .unwrap()
                .computer_control_enabled
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn permission_gate_denies_and_prompts_when_screen_recording_missing() {
        let dir = temp_dir("perm_gate_sr_missing");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("SR Missing").unwrap();
        // Even if previously enabled in SQLite, gate must revert it to disabled.
        store.set_space_computer_control(&space.id, true).unwrap();

        let mut prompt_calls = Vec::new();
        let outcome = enable_space_computer_control_with_checker(
            &store,
            &space.id,
            true,
            || ComputerControlPermissions {
                supported: true,
                screen_recording: false,
                accessibility: true,
            },
            |req| prompt_calls.push(req),
        )
        .unwrap();

        let expected_prompt = PermissionPromptRequest {
            request_screen_recording: true,
            request_accessibility: false,
        };
        assert_eq!(
            outcome,
            EnableComputerControlOutcome::DeniedMissingPermissions {
                permissions: ComputerControlPermissions {
                    supported: true,
                    screen_recording: false,
                    accessibility: true,
                },
                prompted: expected_prompt,
            }
        );
        assert_eq!(prompt_calls, vec![expected_prompt]);
        assert!(
            !store
                .get_space(&space.id)
                .unwrap()
                .unwrap()
                .computer_control_enabled
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn permission_gate_denies_and_prompts_when_accessibility_missing() {
        let dir = temp_dir("perm_gate_ax_missing");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("AX Missing").unwrap();

        let mut prompt_calls = Vec::new();
        let outcome = enable_space_computer_control_with_checker(
            &store,
            &space.id,
            true,
            || ComputerControlPermissions {
                supported: true,
                screen_recording: true,
                accessibility: false,
            },
            |req| prompt_calls.push(req),
        )
        .unwrap();

        let expected_prompt = PermissionPromptRequest {
            request_screen_recording: false,
            request_accessibility: true,
        };
        assert_eq!(
            outcome,
            EnableComputerControlOutcome::DeniedMissingPermissions {
                permissions: ComputerControlPermissions {
                    supported: true,
                    screen_recording: true,
                    accessibility: false,
                },
                prompted: expected_prompt,
            }
        );
        assert_eq!(prompt_calls, vec![expected_prompt]);
        assert!(
            !store
                .get_space(&space.id)
                .unwrap()
                .unwrap()
                .computer_control_enabled
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn permission_gate_recheck_enables_after_permissions_are_granted() {
        let dir = temp_dir("perm_gate_recheck");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Recheck Flow").unwrap();

        let mut perms = ComputerControlPermissions {
            supported: true,
            screen_recording: false,
            accessibility: false,
        };
        let mut prompt_calls = Vec::new();

        // Step 1: Initial click with both missing -> stays disabled, prompts both.
        let first = enable_space_computer_control_with_checker(
            &store,
            &space.id,
            true,
            || perms,
            |req| prompt_calls.push(req),
        )
        .unwrap();
        assert_eq!(
            first,
            EnableComputerControlOutcome::DeniedMissingPermissions {
                permissions: perms,
                prompted: PermissionPromptRequest {
                    request_screen_recording: true,
                    request_accessibility: true,
                },
            }
        );
        assert_eq!(prompt_calls.len(), 1);
        assert!(
            !store
                .get_space(&space.id)
                .unwrap()
                .unwrap()
                .computer_control_enabled
        );

        // Step 2: User grants Accessibility only, clicks "Re-check & Enable" (trigger_prompts = false).
        perms.accessibility = true;
        let second = enable_space_computer_control_with_checker(
            &store,
            &space.id,
            false,
            || perms,
            |req| prompt_calls.push(req),
        )
        .unwrap();
        assert_eq!(
            second,
            EnableComputerControlOutcome::DeniedMissingPermissions {
                permissions: perms,
                prompted: PermissionPromptRequest::default(),
            }
        );
        assert_eq!(prompt_calls.len(), 1);
        assert!(
            !store
                .get_space(&space.id)
                .unwrap()
                .unwrap()
                .computer_control_enabled
        );

        // Step 3: User grants Screen Recording too, clicks "Re-check & Enable" -> enables!
        perms.screen_recording = true;
        let third = enable_space_computer_control_with_checker(
            &store,
            &space.id,
            false,
            || perms,
            |req| prompt_calls.push(req),
        )
        .unwrap();
        assert_eq!(
            third,
            EnableComputerControlOutcome::Enabled { permissions: perms }
        );
        assert_eq!(prompt_calls.len(), 1);
        assert!(
            store
                .get_space(&space.id)
                .unwrap()
                .unwrap()
                .computer_control_enabled
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn permission_gate_denies_unsupported_os_and_root_space_without_prompting() {
        let dir = temp_dir("perm_gate_edge");
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("Unsupported OS").unwrap();

        let mut prompted = false;
        let outcome = enable_space_computer_control_with_checker(
            &store,
            &space.id,
            true,
            || ComputerControlPermissions {
                supported: false,
                screen_recording: false,
                accessibility: false,
            },
            |_| prompted = true,
        )
        .unwrap();
        assert!(matches!(
            outcome,
            EnableComputerControlOutcome::DeniedMissingPermissions {
                prompted: PermissionPromptRequest {
                    request_screen_recording: false,
                    request_accessibility: false,
                },
                ..
            }
        ));
        assert!(!prompted);

        // Root space must error out without prompting.
        let err = enable_space_computer_control_with_checker(
            &store,
            crate::ROOT_SPACE_ID,
            true,
            || ComputerControlPermissions {
                supported: true,
                screen_recording: false,
                accessibility: false,
            },
            |_| prompted = true,
        );
        assert!(err.is_err());
        assert!(!prompted);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
