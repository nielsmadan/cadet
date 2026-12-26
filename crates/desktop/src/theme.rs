use gpui::{App, Hsla, WindowAppearance, px, rgb};
use gpui_component::Theme;

use crate::prefs::ThemeMode;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CadetPalette {
    pub is_dark: bool,
    pub canvas: Hsla,
    pub sidebar: Hsla,
    pub surface: Hsla,
    pub surface_elevated: Hsla,
    pub surface_hover: Hsla,
    pub surface_selected: Hsla,
    pub border: Hsla,
    pub border_subtle: Hsla,
    pub border_strong: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_muted: Hsla,
    pub accent_foreground: Hsla,
    pub status_initial: Hsla,
    pub status_active: Hsla,
    pub status_blocked: Hsla,
    pub status_terminal: Hsla,
    pub priority_urgent: Hsla,
    pub priority_high: Hsla,
    pub priority_normal: Hsla,
    pub priority_low: Hsla,
    pub due_overdue: Hsla,
    pub due_today: Hsla,
    pub due_upcoming: Hsla,
    pub danger: Hsla,
    pub warning: Hsla,
    pub success: Hsla,
    pub mono_font: &'static str,
}

impl CadetPalette {
    pub fn dark() -> Self {
        let accent: Hsla = rgb(0x6470d8).into();
        Self {
            is_dark: true,
            canvas: rgb(0x08090a).into(),
            sidebar: rgb(0x0f1011).into(),
            surface: rgb(0x141516).into(),
            surface_elevated: rgb(0x1c1d1e).into(),
            surface_hover: rgb(0x1f2023).into(),
            surface_selected: rgb(0x24262b).into(),
            border: rgb(0x26282c).into(),
            border_subtle: rgb(0x1c1e21).into(),
            border_strong: rgb(0x34373d).into(),
            text_primary: rgb(0xf0f1f4).into(),
            text_secondary: rgb(0xa6abb5).into(),
            text_muted: rgb(0x727884).into(),
            accent,
            accent_hover: rgb(0x7480e4).into(),
            accent_muted: accent.alpha(0.18),
            accent_foreground: rgb(0xffffff).into(),
            status_initial: rgb(0x8a919e).into(),
            status_active: rgb(0xe2b93b).into(),
            status_blocked: rgb(0xe0824a).into(),
            status_terminal: rgb(0x4ea772).into(),
            priority_urgent: rgb(0xff4d6d).into(),
            priority_high: rgb(0xe5534b).into(),
            priority_normal: rgb(0xe2b93b).into(),
            priority_low: rgb(0x727884).into(),
            due_overdue: rgb(0xe5534b).into(),
            due_today: rgb(0xe29a3b).into(),
            due_upcoming: rgb(0x8a919e).into(),
            danger: rgb(0xe5534b).into(),
            warning: rgb(0xe29a3b).into(),
            success: rgb(0x4ea772).into(),
            mono_font: default_mono_font(),
        }
    }

    pub fn light() -> Self {
        let accent: Hsla = rgb(0x4f5bd5).into();
        Self {
            is_dark: false,
            canvas: rgb(0xf5f6f8).into(),
            sidebar: rgb(0xeceef2).into(),
            surface: rgb(0xffffff).into(),
            surface_elevated: rgb(0xffffff).into(),
            surface_hover: rgb(0xe8eaef).into(),
            surface_selected: rgb(0xe1e4ec).into(),
            border: rgb(0xdbe0e8).into(),
            border_subtle: rgb(0xe6e9ef).into(),
            border_strong: rgb(0xc4cbd6).into(),
            text_primary: rgb(0x111318).into(),
            text_secondary: rgb(0x4b5162).into(),
            text_muted: rgb(0x6f7687).into(),
            accent,
            accent_hover: rgb(0x424ec4).into(),
            accent_muted: accent.alpha(0.12),
            accent_foreground: rgb(0xffffff).into(),
            status_initial: rgb(0x6f7687).into(),
            status_active: rgb(0xb97c10).into(),
            status_blocked: rgb(0xc2541c).into(),
            status_terminal: rgb(0x1f7a4c).into(),
            priority_urgent: rgb(0xc81e45).into(),
            priority_high: rgb(0xc9362e).into(),
            priority_normal: rgb(0xb97c10).into(),
            priority_low: rgb(0x6f7687).into(),
            due_overdue: rgb(0xc9362e).into(),
            due_today: rgb(0xb86214).into(),
            due_upcoming: rgb(0x6f7687).into(),
            danger: rgb(0xc9362e).into(),
            warning: rgb(0xb86214).into(),
            success: rgb(0x1f7a4c).into(),
            mono_font: default_mono_font(),
        }
    }

    pub fn for_mode(mode: gpui_component::ThemeMode) -> Self {
        if mode.is_dark() {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

pub fn resolve_theme_mode(
    mode: ThemeMode,
    window_appearance: WindowAppearance,
) -> gpui_component::ThemeMode {
    match mode {
        ThemeMode::System => window_appearance.into(),
        ThemeMode::Dark => gpui_component::ThemeMode::Dark,
        ThemeMode::Light => gpui_component::ThemeMode::Light,
    }
}

pub fn apply_theme(
    mode: ThemeMode,
    window_appearance: WindowAppearance,
    cx: &mut App,
) -> CadetPalette {
    let resolved = resolve_theme_mode(mode, window_appearance);
    let palette = CadetPalette::for_mode(resolved);
    let semantic_foreground = if palette.is_dark {
        palette.canvas
    } else {
        palette.accent_foreground
    };

    // Separate change and update calls: Theme::update reloads the mode's default theme on mode change.
    Theme::change(resolved, None, cx);
    Theme::update(cx, |theme| {
        theme.background = palette.canvas;
        theme.foreground = palette.text_primary;
        theme.secondary = palette.surface;
        theme.secondary_foreground = palette.text_primary;
        theme.secondary_hover = palette.surface_hover;
        theme.secondary_active = palette.surface_selected;
        theme.muted = palette.surface_elevated;
        theme.muted_foreground = palette.text_muted;
        theme.border = palette.border;
        theme.input = palette.border_strong;
        theme.ring = palette.accent;
        theme.accent = palette.accent_muted;
        theme.accent_foreground = palette.text_primary;
        theme.primary = palette.accent;
        theme.primary_hover = palette.accent_hover;
        theme.primary_active = palette.accent_hover;
        theme.primary_foreground = palette.accent_foreground;
        theme.button = palette.surface_elevated;
        theme.button_foreground = palette.text_primary;
        theme.button_hover = palette.surface_hover;
        theme.button_active = palette.surface_selected;
        theme.button_primary = palette.accent;
        theme.button_primary_foreground = palette.accent_foreground;
        theme.button_primary_hover = palette.accent_hover;
        theme.button_primary_active = palette.accent_hover;
        theme.popover = palette.surface_elevated;
        theme.popover_foreground = palette.text_primary;
        theme.sidebar = palette.sidebar;
        theme.sidebar_foreground = palette.text_secondary;
        theme.sidebar_border = palette.border_subtle;
        theme.sidebar_accent = palette.surface_hover;
        theme.sidebar_accent_foreground = palette.text_primary;
        theme.sidebar_primary = palette.accent;
        theme.sidebar_primary_foreground = palette.accent_foreground;
        theme.colors.list = palette.canvas;
        theme.list_even = palette.canvas;
        theme.list_head = palette.canvas;
        theme.list_hover = palette.surface_hover;
        theme.list_active = palette.surface_selected;
        theme.list_active_border = palette.accent;
        theme.selection = palette.accent_muted;
        theme.caret = palette.accent;
        theme.link = palette.accent;
        theme.link_hover = palette.accent_hover;
        theme.link_active = palette.accent_hover;
        theme.danger = palette.danger;
        theme.danger_foreground = semantic_foreground;
        theme.warning = palette.warning;
        theme.warning_foreground = semantic_foreground;
        theme.success = palette.success;
        theme.success_foreground = semantic_foreground;
        theme.info = palette.accent;
        theme.info_foreground = palette.accent_foreground;
        theme.title_bar = palette.sidebar;
        theme.title_bar_border = palette.border_subtle;
        theme.status_bar = palette.sidebar;
        theme.status_bar_border = palette.border_subtle;
        theme.scrollbar = palette.canvas;
        theme.scrollbar_thumb = palette.border_strong;
        theme.scrollbar_thumb_hover = palette.text_muted;
        theme.window_border = palette.border;
        theme.radius = px(6.);
        theme.radius_lg = px(8.);
        theme.font_size = px(13.);
        theme.mono_font_size = px(12.);
        theme.mono_font_family = palette.mono_font.into();
    });

    palette
}

const fn default_mono_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "DejaVu Sans Mono"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Context, Render, TestAppContext, Window, div, prelude::*};
    use gpui_component::{ActiveTheme as _, Root};

    struct EmptyView;

    impl Render for EmptyView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = cx.theme();
            div()
                .size_full()
                .bg(theme.background)
                .text_color(theme.foreground)
        }
    }

    #[test]
    fn system_mode_follows_window_appearance_and_explicit_overrides() {
        assert_eq!(
            resolve_theme_mode(ThemeMode::System, WindowAppearance::Dark),
            gpui_component::ThemeMode::Dark
        );
        assert_eq!(
            resolve_theme_mode(ThemeMode::System, WindowAppearance::VibrantDark),
            gpui_component::ThemeMode::Dark
        );
        assert_eq!(
            resolve_theme_mode(ThemeMode::System, WindowAppearance::Light),
            gpui_component::ThemeMode::Light
        );
        assert_eq!(
            resolve_theme_mode(ThemeMode::System, WindowAppearance::VibrantLight),
            gpui_component::ThemeMode::Light
        );
        assert_eq!(
            resolve_theme_mode(ThemeMode::Dark, WindowAppearance::Light),
            gpui_component::ThemeMode::Dark
        );
        assert_eq!(
            resolve_theme_mode(ThemeMode::Light, WindowAppearance::Dark),
            gpui_component::ThemeMode::Light
        );
    }

    #[test]
    fn dark_and_light_palettes_have_distinct_surfaces_text_and_borders() {
        let dark = CadetPalette::dark();
        let light = CadetPalette::light();
        assert!(dark.is_dark);
        assert!(!light.is_dark);
        assert_ne!(dark.canvas, light.canvas);
        assert_ne!(dark.text_primary, light.text_primary);
        assert_ne!(dark.border, light.border);
        assert_ne!(dark.accent, light.accent);
    }

    #[gpui::test]
    fn apply_theme_updates_global_theme_and_opens_root_window(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);

        let dark_palette =
            cx.update(|cx| apply_theme(ThemeMode::Dark, WindowAppearance::Light, cx));
        cx.read(|cx| {
            let theme = cx.theme();
            assert!(theme.is_dark());
            assert_eq!(theme.background, dark_palette.canvas);
            assert_eq!(theme.foreground, dark_palette.text_primary);
            assert_eq!(theme.border, dark_palette.border);
            assert_eq!(theme.ring, dark_palette.accent);
            assert_eq!(theme.secondary, dark_palette.surface);
            assert_eq!(theme.popover, dark_palette.surface_elevated);
            assert_eq!(theme.danger_foreground, dark_palette.canvas);
            assert_eq!(theme.warning_foreground, dark_palette.canvas);
            assert_eq!(theme.success_foreground, dark_palette.canvas);
        });

        let light_palette =
            cx.update(|cx| apply_theme(ThemeMode::Light, WindowAppearance::Dark, cx));
        cx.read(|cx| {
            let theme = cx.theme();
            assert!(!theme.is_dark());
            assert_eq!(theme.background, light_palette.canvas);
            assert_eq!(theme.foreground, light_palette.text_primary);
            assert_eq!(theme.border, light_palette.border);
            assert_eq!(theme.ring, light_palette.accent);
            assert_eq!(theme.danger_foreground, light_palette.accent_foreground);
            assert_eq!(theme.warning_foreground, light_palette.accent_foreground);
            assert_eq!(theme.success_foreground, light_palette.accent_foreground);
            assert_ne!(theme.background, dark_palette.canvas);
        });

        cx.add_window(|window, cx| {
            let view = cx.new(|_| EmptyView);
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| cx.windows().len()), 1);
    }
}
