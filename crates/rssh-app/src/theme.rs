use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode};
use gpui_kit::{App, Font, Hsla, Rgba, font, px, rgb};
use rssh_config::ThemeChoice;

#[derive(Clone, Copy)]
pub struct RsshTokens {
    pub bg_canvas: Hsla,
    pub bg_app: Hsla,
    pub bg_sidebar: Hsla,
    pub bg_elevated: Hsla,
    pub bg_hover: Hsla,
    pub bg_active: Hsla,
    pub border_subtle: Hsla,
    pub border_subtle_solid: Hsla,
    pub border_strong: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent_primary: Hsla,
    pub accent_hover: Hsla,
    pub accent_subtle: Hsla,
    pub status_connected: Hsla,
    pub status_connecting: Hsla,
    pub status_error: Hsla,
    pub status_transfer: Hsla,
    pub status_foreground: Hsla,
}

impl RsshTokens {
    pub fn new(choice: ThemeChoice) -> Self {
        let dark_canvas = rgb(0x0D0F13).into();
        let obsidian = Self {
            bg_canvas: dark_canvas,
            bg_app: rgb(0x11141A).into(),
            bg_sidebar: rgb(0x141820).into(),
            bg_elevated: rgb(0x1A1F2B).into(),
            bg_hover: rgb(0x222836).into(),
            bg_active: rgb(0x272F40).into(),
            border_subtle: with_alpha(rgb(0xFFFFFF).into(), 0.06),
            border_subtle_solid: rgb(0x232938).into(),
            border_strong: with_alpha(rgb(0x6EA8FE).into(), 0.45),
            text_primary: rgb(0xE6EDF5).into(),
            text_secondary: rgb(0x94A3B8).into(),
            text_muted: rgb(0x5B677A).into(),
            accent_primary: rgb(0x5B9BFF).into(),
            accent_hover: rgb(0x78AEFF).into(),
            accent_subtle: with_alpha(rgb(0x5B9BFF).into(), 0.14),
            status_connected: rgb(0x34D399).into(),
            status_connecting: rgb(0xFBBF24).into(),
            status_error: rgb(0xF87171).into(),
            status_transfer: rgb(0x38BDF8).into(),
            status_foreground: dark_canvas,
        };
        match choice {
            ThemeChoice::ObsidianSlate => obsidian,
            ThemeChoice::PorcelainMist => {
                let canvas = rgb(0xFAFBFD).into();
                let app = rgb(0xF2F4F8).into();
                let sidebar = rgb(0xECEFF5).into();
                let elevated = rgb(0xFFFFFF).into();
                let border = rgb(0xE2E8F0).into();
                let primary = rgb(0x0F172A).into();
                let secondary = rgb(0x475569).into();
                let accent = rgb(0x2563EB).into();

                // Porcelain Mist specifies base colors. Derive its interaction
                // surfaces and text from those colors and share the status palette.
                Self {
                    bg_canvas: canvas,
                    bg_app: app,
                    bg_sidebar: sidebar,
                    bg_elevated: elevated,
                    bg_hover: mix(sidebar, accent, 0.06),
                    bg_active: mix(sidebar, accent, 0.14),
                    border_subtle: border,
                    border_subtle_solid: border,
                    border_strong: with_alpha(accent, 0.45),
                    text_primary: primary,
                    text_secondary: secondary,
                    text_muted: mix(secondary, elevated, 0.27),
                    accent_primary: accent,
                    accent_hover: mix(accent, primary, 0.14),
                    accent_subtle: with_alpha(accent, 0.14),
                    ..obsidian
                }
            }
        }
    }
}

pub fn apply_rssh_theme(choice: ThemeChoice, cx: &mut App) {
    let t = RsshTokens::new(choice);
    let mode = match choice {
        ThemeChoice::ObsidianSlate => ThemeMode::Dark,
        ThemeChoice::PorcelainMist => ThemeMode::Light,
    };
    Theme::change(mode, None, cx);

    let fonts = cx.text_system().all_font_names();
    let ui_family = ["Segoe UI Variable", "Inter", "Microsoft YaHei UI"]
        .into_iter()
        .find(|family| fonts.iter().any(|font| font.eq_ignore_ascii_case(family)));
    let mono_family = ["JetBrains Mono", "Cascadia Mono", "Consolas"]
        .into_iter()
        .find(|family| fonts.iter().any(|font| font.eq_ignore_ascii_case(family)));
    let on_accent = match choice {
        ThemeChoice::ObsidianSlate => t.bg_canvas,
        ThemeChoice::PorcelainMist => t.bg_elevated,
    };
    let on_status = t.status_foreground;

    Theme::update(cx, |theme| {
        if let Some(family) = ui_family {
            theme.font_family = family.into();
        }
        if let Some(family) = mono_family {
            theme.mono_font_family = family.into();
        }
        // GPUI Kit uses this value as its rem size. Shell typography uses
        // explicit pixel sizes while the rem grid keeps its 4px unit.
        theme.font_size = px(16.);
        theme.radius = px(6.);
        theme.radius_lg = px(12.);
        let c = &mut theme.colors;
        c.background = t.bg_elevated;
        c.foreground = t.text_primary;
        c.title_bar = t.bg_app;
        c.title_bar_border = t.border_subtle;
        c.status_bar = t.bg_app;
        c.status_bar_border = t.border_subtle;
        c.window_border = t.border_subtle_solid;
        c.border = t.border_subtle;
        c.input = t.border_subtle_solid;
        c.caret = t.accent_primary;
        c.ring = t.border_strong;
        c.selection = t.accent_subtle;
        c.popover = t.bg_elevated;
        c.popover_foreground = t.text_primary;
        c.overlay = with_alpha(on_status, 0.56);
        c.accent = t.accent_subtle;
        c.accent_foreground = t.accent_primary;
        c.primary = t.accent_primary;
        c.primary_hover = t.accent_hover;
        c.primary_active = t.accent_hover;
        c.primary_foreground = on_accent;
        c.secondary = t.bg_elevated;
        c.secondary_hover = t.bg_hover;
        c.secondary_active = t.bg_active;
        c.secondary_foreground = t.text_secondary;
        c.button = t.bg_elevated;
        c.button_hover = t.bg_hover;
        c.button_active = t.bg_active;
        c.button_foreground = t.text_primary;
        c.button_primary = c.primary;
        c.button_primary_hover = c.primary_hover;
        c.button_primary_active = c.primary_active;
        c.button_primary_foreground = c.primary_foreground;
        c.button_secondary = c.secondary;
        c.button_secondary_hover = c.secondary_hover;
        c.button_secondary_active = c.secondary_active;
        c.button_secondary_foreground = c.secondary_foreground;
        c.success = t.status_connected;
        c.success_foreground = on_status;
        c.success_hover = mix(t.status_connected, t.bg_elevated, 0.15);
        c.success_active = c.success_hover;
        c.button_success = c.success;
        c.button_success_foreground = c.success_foreground;
        c.button_success_hover = c.success_hover;
        c.button_success_active = c.success_active;
        c.warning = t.status_connecting;
        c.warning_foreground = on_status;
        c.warning_hover = mix(t.status_connecting, t.bg_elevated, 0.15);
        c.warning_active = c.warning_hover;
        c.button_warning = c.warning;
        c.button_warning_foreground = c.warning_foreground;
        c.button_warning_hover = c.warning_hover;
        c.button_warning_active = c.warning_active;
        c.danger = t.status_error;
        c.danger_foreground = on_status;
        c.danger_hover = mix(t.status_error, t.bg_elevated, 0.15);
        c.danger_active = c.danger_hover;
        c.button_danger = c.danger;
        c.button_danger_foreground = c.danger_foreground;
        c.button_danger_hover = c.danger_hover;
        c.button_danger_active = c.danger_active;
        c.info = t.status_transfer;
        c.info_foreground = on_status;
        c.info_hover = mix(t.status_transfer, t.bg_elevated, 0.15);
        c.info_active = c.info_hover;
        c.button_info = c.info;
        c.button_info_foreground = c.info_foreground;
        c.button_info_hover = c.info_hover;
        c.button_info_active = c.info_active;
        c.link = t.accent_primary;
        c.link_hover = t.accent_hover;
        c.link_active = t.accent_hover;
        c.muted = t.bg_hover;
        c.muted_foreground = t.text_muted;
        c.sidebar = t.bg_sidebar;
        c.sidebar_border = t.border_subtle;
        c.sidebar_foreground = t.text_primary;
        c.sidebar_accent = t.bg_hover;
        c.sidebar_accent_foreground = t.text_primary;
        c.sidebar_primary = t.bg_active;
        c.sidebar_primary_foreground = t.text_primary;
        c.tab = t.bg_app;
        c.tab_foreground = t.text_secondary;
        c.tab_active = t.bg_active;
        c.tab_active_foreground = t.text_primary;
        c.tab_bar = t.bg_app;
        c.list = t.bg_sidebar;
        c.list_even = t.bg_sidebar;
        c.list_hover = t.bg_hover;
        c.list_active = t.bg_active;
        c.list_active_border = t.border_subtle;
        c.list_highlight_foreground = t.accent_primary;
        c.scrollbar = t.bg_sidebar;
        c.scrollbar_thumb = t.border_subtle_solid;
        c.scrollbar_thumb_hover = t.text_muted;
        c.drop_target = t.accent_subtle;
        c.drag_border = t.border_strong;
        c.progress_bar = t.status_transfer;
    });
}

pub fn ui_font(cx: &App) -> Font {
    font(cx.theme().font_family.clone())
}

fn with_alpha(color: Hsla, alpha: f32) -> Hsla {
    Hsla { a: alpha, ..color }
}

fn mix(base: Hsla, color: Hsla, factor: f32) -> Hsla {
    let base = Rgba::from(base);
    let color = Rgba::from(color);
    Rgba {
        r: base.r + (color.r - base.r) * factor,
        g: base.g + (color.g - base.g) * factor,
        b: base.b + (color.b - base.b) * factor,
        a: base.a + (color.a - base.a) * factor,
    }
    .into()
}
