//! Per-OS UI details (#HorsieDev/213): shortcut spelling in UI copy and the Linux UI font.
//! macOS keeps its exact strings and fonts.

/// Picks the macOS spelling of a shortcut label (`⌘V`) or the Linux/Windows one (`Ctrl+V`).
pub const fn shortcut(mac: &'static str, other: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        mac
    } else {
        other
    }
}

/// UI families tried on Linux, in order, in place of `.SystemUIFont`. GPUI maps that name to
/// "IBM Plex Sans" on Linux, which few desktops install, so every text run would log a failed
/// font load before falling back. Inter and Noto Sans first, then the GNOME/Ubuntu defaults,
/// then the near-universal DejaVu/Liberation.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const LINUX_UI_FONT_CHAIN: [&str; 8] = [
    "Inter",
    "Noto Sans",
    "Ubuntu",
    "Adwaita Sans",
    "Cantarell",
    "DejaVu Sans",
    "Liberation Sans",
    "IBM Plex Sans",
];

/// The first family of [`LINUX_UI_FONT_CHAIN`] that is installed, matched case-insensitively.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn pick_ui_font<'a>(installed: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    let installed: Vec<String> = installed.into_iter().map(str::to_lowercase).collect();
    LINUX_UI_FONT_CHAIN
        .into_iter()
        .find(|family| installed.iter().any(|i| *i == family.to_lowercase()))
}

/// Names an installed UI family on the theme so GPUI never resolves `.SystemUIFont` on Linux.
/// Call right after the first `Theme::change`, in the same update: gpui-kit's own probe is
/// deferred and skips a theme whose family is already named. When nothing in the chain is
/// installed, `.SystemUIFont` stays and GPUI's fallback stack applies.
#[cfg(target_os = "linux")]
pub fn apply_linux_ui_font(cx: &mut gpui::App) {
    use gpui_kit::component::Theme;
    let names = cx.text_system().all_font_names();
    match pick_ui_font(names.iter().map(String::as_str)) {
        Some(family) => {
            tracing::info!(family, "UI font");
            Theme::update(cx, |theme| theme.font_family = family.into());
        }
        None => tracing::warn!(
            chain = ?LINUX_UI_FONT_CHAIN,
            "no UI font from the chain is installed; using GPUI's fallback"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_label_matches_the_os() {
        let label = shortcut("⌘V", "Ctrl+V");
        if cfg!(target_os = "macos") {
            assert_eq!(label, "⌘V");
        } else {
            assert_eq!(label, "Ctrl+V");
        }
    }

    #[test]
    fn ui_font_follows_the_chain_order() {
        assert_eq!(
            pick_ui_font(["DejaVu Sans", "Noto Sans", "Inter"]),
            Some("Inter")
        );
        assert_eq!(
            pick_ui_font(["DejaVu Sans", "noto sans"]),
            Some("Noto Sans")
        );
        assert_eq!(
            pick_ui_font(["Liberation Mono", "DejaVu Sans"]),
            Some("DejaVu Sans")
        );
        assert_eq!(pick_ui_font(["Liberation Mono"]), None);
        assert_eq!(pick_ui_font([]), None);
    }
}
