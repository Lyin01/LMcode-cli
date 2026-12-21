//! LMcode Native Desktop — Refined design tokens and styled widget themes.
//!
//! Follows `apps/lmcode-desktop/src/renderer/styles/globals.css` and
//! `make-interfaces-feel-better` principles:
//! - Concentric radii (composer card 16px, inner controls 8px, send circle 16px)
//! - Zero double-borders (borderless transparent editor inside composer card)
//! - Quiet 1px structural hairlines instead of harsh boxed borders
//! - Full dark/light custom overlay menu styling for all dropdown pick_lists

use iced::border::Radius;
use iced::overlay::menu;
use iced::theme::Palette;
use iced::widget::{
    button, checkbox, container, pick_list, rule, scrollable, text_editor, text_input, toggler,
};
use iced::{Background, Border, Color, Font, Shadow, Theme, Vector};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "深色",
            Self::Light => "浅色",
        }
    }
}

/// Complete semantic color palette for a theme mode.
#[derive(Debug, Clone, Copy)]
pub struct LmTokens {
    pub bg_base: Color,
    pub bg_sidebar: Color,
    pub bg_surface: Color,
    pub bg_elevated: Color,
    pub bg_hover: Color,
    pub bg_active: Color,
    pub bg_bubble: Color,
    pub bg_code: Color,
    pub border: Color,
    pub border_subtle: Color,
    pub border_strong: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub link: Color,
    pub success: Color,
    pub success_soft: Color,
    pub warning: Color,
    pub warning_soft: Color,
    pub error: Color,
    pub error_soft: Color,
    pub selection: Color,
    /// Signature Claude Desktop warm terracotta accent (used for active Send CTA,
    /// extended thinking indicator, and live parallel-task highlights).
    pub claude_accent: Color,
    pub claude_accent_hover: Color,
    pub claude_accent_soft: Color,
}

pub const DARK_TOKENS: LmTokens = LmTokens {
    bg_base: rgb(0x21, 0x20, 0x1d),
    bg_sidebar: rgb(0x19, 0x18, 0x16),
    bg_surface: rgb(0x2a, 0x29, 0x26),
    bg_elevated: rgb(0x33, 0x31, 0x2d),
    bg_hover: rgb(0x30, 0x2f, 0x2b),
    bg_active: rgb(0x3a, 0x38, 0x34),
    bg_bubble: rgb(0x2f, 0x2e, 0x2a),
    bg_code: rgb(0x1b, 0x1a, 0x18),
    border: rgba(0xf0, 0xec, 0xe4, 0.095),
    border_subtle: rgba(0xf0, 0xec, 0xe4, 0.06),
    border_strong: rgba(0xf0, 0xec, 0xe4, 0.20),
    text_primary: rgb(0xf2, 0xf0, 0xea),
    text_secondary: rgb(0xc8, 0xc4, 0xbb),
    text_muted: rgb(0x8e, 0x8a, 0x82),
    accent: rgb(0xe8, 0xe5, 0xdc),
    accent_soft: rgba(0xf0, 0xec, 0xe4, 0.085),
    link: rgb(0xa8, 0xc4, 0xe7),
    success: rgb(0x6f, 0xbf, 0x8b),
    success_soft: rgba(0x6f, 0xbf, 0x8b, 0.13),
    warning: rgb(0xe0, 0xa9, 0x4f),
    warning_soft: rgba(0xe0, 0xa9, 0x4f, 0.14),
    error: rgb(0xe9, 0x7b, 0x6a),
    error_soft: rgba(0xe9, 0x7b, 0x6a, 0.14),
    selection: rgba(0xd9, 0x77, 0x57, 0.30),
    claude_accent: rgb(0xd9, 0x77, 0x57),
    claude_accent_hover: rgb(0xe3, 0x86, 0x67),
    claude_accent_soft: rgba(0xd9, 0x77, 0x57, 0.15),
};

pub const LIGHT_TOKENS: LmTokens = LmTokens {
    bg_base: rgb(0xfa, 0xf9, 0xf5),
    bg_sidebar: rgb(0xf0, 0xee, 0xe6),
    bg_surface: rgb(0xff, 0xff, 0xff),
    bg_elevated: rgb(0xff, 0xff, 0xff),
    bg_hover: rgb(0xe8, 0xe4, 0xda),
    bg_active: rgb(0xdf, 0xda, 0xce),
    bg_bubble: rgb(0xed, 0xea, 0xe0),
    bg_code: rgb(0xf3, 0xf0, 0xe8),
    border: rgba(0x28, 0x24, 0x1e, 0.105),
    border_subtle: rgba(0x28, 0x24, 0x1e, 0.065),
    border_strong: rgba(0x28, 0x24, 0x1e, 0.22),
    text_primary: rgb(0x1f, 0x1d, 0x1a),
    text_secondary: rgb(0x4c, 0x47, 0x40),
    text_muted: rgb(0x75, 0x6f, 0x66),
    accent: rgb(0x2f, 0x2c, 0x27),
    accent_soft: rgba(0x28, 0x24, 0x1e, 0.065),
    link: rgb(0x2f, 0x5d, 0x90),
    success: rgb(0x2b, 0x78, 0x4e),
    success_soft: rgba(0x2b, 0x78, 0x4e, 0.11),
    warning: rgb(0x94, 0x62, 0x1e),
    warning_soft: rgba(0x94, 0x62, 0x1e, 0.11),
    error: rgb(0xab, 0x42, 0x37),
    error_soft: rgba(0xab, 0x42, 0x37, 0.10),
    selection: rgba(0xc6, 0x61, 0x3f, 0.26),
    claude_accent: rgb(0xc6, 0x61, 0x3f),
    claude_accent_hover: rgb(0xb3, 0x52, 0x32),
    claude_accent_soft: rgba(0xc6, 0x61, 0x3f, 0.115),
};

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgb(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
}

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a)
}

pub fn tokens(mode: ThemeMode) -> LmTokens {
    match mode {
        ThemeMode::Dark => DARK_TOKENS,
        ThemeMode::Light => LIGHT_TOKENS,
    }
}

pub fn ui_font() -> Font {
    #[cfg(windows)]
    {
        Font::with_name("Microsoft YaHei UI")
    }
    #[cfg(target_os = "macos")]
    {
        Font::with_name("PingFang SC")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Font::DEFAULT
    }
}

pub fn mono_font() -> Font {
    #[cfg(windows)]
    {
        Font::with_name("Cascadia Mono")
    }
    #[cfg(not(windows))]
    {
        Font::MONOSPACE
    }
}

pub fn iced_theme(mode: ThemeMode) -> Theme {
    let t = tokens(mode);
    Theme::custom(
        match mode {
            ThemeMode::Dark => "LMcode Dark".to_string(),
            ThemeMode::Light => "LMcode Light".to_string(),
        },
        Palette {
            background: t.bg_base,
            text: t.text_primary,
            primary: t.accent,
            success: t.success,
            warning: t.warning,
            danger: t.error,
        },
    )
}

// ── Rules / Hairlines ───────────────────────────────────────────────────────

pub fn subtle_rule(mode: ThemeMode) -> impl Fn(&Theme) -> rule::Style {
    let t = tokens(mode);
    move |_| rule::Style {
        color: t.border_subtle,
        radius: Radius::new(0.0),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}

pub fn quote_bar_rule(mode: ThemeMode) -> impl Fn(&Theme) -> rule::Style {
    let t = tokens(mode);
    move |_| rule::Style {
        color: Color {
            a: 0.65,
            ..t.claude_accent
        },
        radius: Radius::new(2.0),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}

// ── Container styles ────────────────────────────────────────────────────────

pub fn base_bg(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_base)),
        text_color: Some(t.text_primary),
        ..Default::default()
    }
}

pub fn sidebar_style(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_sidebar)),
        text_color: Some(t.text_primary),
        ..Default::default()
    }
}

pub fn topbar_style(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_base)),
        text_color: Some(t.text_primary),
        ..Default::default()
    }
}

pub fn composer_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_surface)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border,
            width: 1.0,
            radius: Radius::new(20.0),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.28 } else { 0.07 }),
            offset: Vector::new(0.0, 6.0),
            blur_radius: 24.0,
        },
        ..Default::default()
    }
}

pub fn surface_card(mode: ThemeMode, radius: f32) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_surface)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border,
            width: 1.0,
            radius: Radius::new(radius),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.16 } else { 0.045 }),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 8.0,
        },
        ..Default::default()
    }
}

/// Calm editorial container used to group hairline-separated rows inside Full-Screen Settings.
pub fn settings_group_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_surface)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border,
            width: 1.0,
            radius: Radius::new(14.0),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.14 } else { 0.04 }),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 10.0,
        },
        ..Default::default()
    }
}

/// Soft recessed borderless search bar container for sidebar & Settings rail.
pub fn search_pill_box(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(if mode == ThemeMode::Dark {
            rgba(0xf0, 0xec, 0xe4, 0.055)
        } else {
            rgba(0x28, 0x24, 0x1e, 0.05)
        })),
        text_color: Some(t.text_primary),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: Radius::new(10.0),
        },
        ..Default::default()
    }
}

/// Miniature swatch block used for rendering visual Dark/Light theme previews.
pub fn swatch_box(
    bg: Color,
    border_color: Color,
    radius: f32,
) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            color: border_color,
            width: if border_color.a > 0.0 { 1.0 } else { 0.0 },
            radius: Radius::new(radius),
        },
        ..Default::default()
    }
}

pub fn quiet_card(mode: ThemeMode, radius: f32) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(if mode == ThemeMode::Dark {
            rgb(0x26, 0x25, 0x22)
        } else {
            rgb(0xf4, 0xf1, 0xe9)
        })),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border_subtle,
            width: 1.0,
            radius: Radius::new(radius),
        },
        ..Default::default()
    }
}

/// Refined dark-charcoal code block container used in BOTH Dark and Light themes
/// so `iced_highlighter`'s Base16Ocean syntax foreground stays razor-sharp.
pub fn code_block_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(if mode == ThemeMode::Dark {
            rgb(0x1b, 0x1a, 0x18)
        } else {
            rgb(0x26, 0x24, 0x21)
        })),
        text_color: Some(rgb(0xee, 0xec, 0xe6)),
        border: Border {
            color: if mode == ThemeMode::Dark {
                rgba(0xf0, 0xec, 0xe4, 0.11)
            } else {
                rgba(0x28, 0x24, 0x1e, 0.22)
            },
            width: 1.0,
            radius: Radius::new(10.0),
        },
        ..Default::default()
    }
}

pub fn code_block_header(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(if mode == ThemeMode::Dark {
            rgb(0x24, 0x23, 0x20)
        } else {
            rgb(0x31, 0x2e, 0x2a)
        })),
        text_color: Some(rgb(0xb8, 0xb4, 0xaa)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: Radius {
                top_left: 9.0,
                top_right: 9.0,
                bottom_right: 0.0,
                bottom_left: 0.0,
            },
        },
        ..Default::default()
    }
}

pub fn floating_toast_card(mode: ThemeMode, is_error: bool) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    let (bg, fg, border_c) = if is_error {
        (
            if mode == ThemeMode::Dark {
                rgb(0x35, 0x22, 0x20)
            } else {
                rgb(0xfd, 0xf2, 0xf0)
            },
            t.error,
            Color { a: 0.45, ..t.error },
        )
    } else {
        (t.bg_elevated, t.text_primary, t.border_strong)
    };
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border: Border {
            color: border_c,
            width: 1.0,
            radius: Radius::new(10.0),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.42 } else { 0.14 }),
            offset: Vector::new(0.0, 6.0),
            blur_radius: 20.0,
        },
        ..Default::default()
    }
}

pub fn modal_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_elevated)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border_strong,
            width: 1.0,
            radius: Radius::new(14.0),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.55 } else { 0.22 }),
            offset: Vector::new(0.0, 14.0),
            blur_radius: 36.0,
        },
        ..Default::default()
    }
}

pub fn popover_menu_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_elevated)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.border_strong,
            width: 1.0,
            radius: Radius::new(12.0),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.48 } else { 0.16 }),
            offset: Vector::new(0.0, 8.0),
            blur_radius: 24.0,
        },
        ..Default::default()
    }
}

pub fn tooltip_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(if mode == ThemeMode::Dark {
            rgb(0x36, 0x35, 0x31)
        } else {
            rgb(0x28, 0x26, 0x23)
        })),
        text_color: Some(rgb(0xf5, 0xf3, 0xed)),
        border: Border {
            color: t.border,
            width: 1.0,
            radius: Radius::new(6.0),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, 0.28),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 10.0,
        },
        ..Default::default()
    }
}

pub fn overlay_scrim() -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(rgba(0x0d, 0x0c, 0x0b, 0.48))),
        ..Default::default()
    }
}

pub fn drop_zone_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_elevated)),
        text_color: Some(t.text_primary),
        border: Border {
            color: t.claude_accent,
            width: 2.0,
            radius: Radius::new(16.0),
        },
        shadow: Shadow {
            color: rgba(0, 0, 0, 0.36),
            offset: Vector::new(0.0, 10.0),
            blur_radius: 28.0,
        },
        ..Default::default()
    }
}

pub fn claude_pill_button(
    mode: ThemeMode,
    active: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = if active {
            t.claude_accent_soft
        } else {
            match status {
                button::Status::Hovered => t.bg_hover,
                button::Status::Pressed => t.bg_active,
                _ => Color::TRANSPARENT,
            }
        };
        let fg = if active {
            t.claude_accent
        } else {
            match status {
                button::Status::Hovered => t.text_primary,
                _ => t.text_secondary,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: if active {
                    Color {
                        a: 0.30,
                        ..t.claude_accent
                    }
                } else {
                    Color::TRANSPARENT
                },
                width: if active { 1.0 } else { 0.0 },
                radius: Radius::new(7.0),
            },
            ..Default::default()
        }
    }
}

pub fn transparent_backdrop_button() -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, _| button::Style {
        background: None,
        text_color: Color::TRANSPARENT,
        border: Border::default(),
        ..Default::default()
    }
}

pub fn bubble_card(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_bubble)),
        text_color: Some(t.text_primary),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: Radius::new(18.0),
        },
        ..Default::default()
    }
}

pub fn code_box(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_code)),
        text_color: Some(t.text_secondary),
        border: Border {
            color: t.border_subtle,
            width: 1.0,
            radius: Radius::new(8.0),
        },
        ..Default::default()
    }
}

pub fn drawer_style(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_sidebar)),
        text_color: Some(t.text_primary),
        ..Default::default()
    }
}

pub fn segment_container(mode: ThemeMode) -> impl Fn(&Theme) -> container::Style {
    let t = tokens(mode);
    move |_| container::Style {
        background: Some(Background::Color(t.bg_code)),
        border: Border {
            color: t.border_subtle,
            width: 1.0,
            radius: Radius::new(7.0),
        },
        ..Default::default()
    }
}

pub fn badge_style(bg: Color, fg: Color, border: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border: Border {
            color: border,
            width: 1.0,
            radius: Radius::new(6.0),
        },
        ..Default::default()
    }
}

// ── Button styles ───────────────────────────────────────────────────────────

pub fn send_circle_button(
    mode: ThemeMode,
    ready: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = if !ready {
            t.bg_hover
        } else {
            match status {
                button::Status::Hovered | button::Status::Pressed => t.claude_accent_hover,
                _ => t.claude_accent,
            }
        };
        let fg = if ready { Color::WHITE } else { t.text_muted };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(17.0),
            },
            ..Default::default()
        }
    }
}

/// Signature Claude Desktop terracotta primary CTA button (used for Save / Confirm).
pub fn terracotta_button(mode: ThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => t.claude_accent_hover,
            button::Status::Disabled => t.bg_active,
            button::Status::Active => t.claude_accent,
        };
        let fg = match status {
            button::Status::Disabled => t.text_muted,
            _ => Color::WHITE,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(9.0),
            },
            ..Default::default()
        }
    }
}

/// Claude Desktop warm soft-terracotta "New chat" pill button in sidebar.
pub fn cta_new_chat_button(mode: ThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Hovered => Color {
                a: if mode == ThemeMode::Dark { 0.24 } else { 0.18 },
                ..t.claude_accent
            },
            button::Status::Pressed => Color {
                a: if mode == ThemeMode::Dark { 0.30 } else { 0.24 },
                ..t.claude_accent
            },
            _ => t.claude_accent_soft,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: t.claude_accent,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(10.0),
            },
            ..Default::default()
        }
    }
}

/// Borderless warm surface chip for Welcome quick-start prompts and provider presets.
pub fn subtle_chip_button(mode: ThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Hovered => t.bg_active,
            button::Status::Pressed => t.bg_elevated,
            button::Status::Disabled => t.bg_code,
            _ => {
                if mode == ThemeMode::Dark {
                    rgba(0xf0, 0xec, 0xe4, 0.06)
                } else {
                    rgba(0x28, 0x24, 0x1e, 0.055)
                }
            }
        };
        let fg = match status {
            button::Status::Hovered | button::Status::Pressed => t.text_primary,
            button::Status::Disabled => t.text_muted,
            _ => t.text_secondary,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(10.0),
            },
            ..Default::default()
        }
    }
}

/// Full-Screen Settings left navigation rail item.
pub fn settings_nav_button(
    mode: ThemeMode,
    active: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = if active {
            t.claude_accent_soft
        } else {
            match status {
                button::Status::Hovered => t.bg_hover,
                button::Status::Pressed => t.bg_active,
                _ => Color::TRANSPARENT,
            }
        };
        let fg = if active {
            t.text_primary
        } else {
            match status {
                button::Status::Hovered => t.text_primary,
                _ => t.text_secondary,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(10.0),
            },
            ..Default::default()
        }
    }
}

/// Rich selectable option card (Theme Preview, Thinking Budget, Permission, Sandbox, Computer Use).
pub fn radio_card_button(
    mode: ThemeMode,
    selected: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = if selected {
            t.claude_accent_soft
        } else {
            match status {
                button::Status::Hovered => t.bg_hover,
                button::Status::Pressed => t.bg_active,
                _ => t.bg_surface,
            }
        };
        let border_color = if selected {
            t.claude_accent
        } else {
            match status {
                button::Status::Hovered => t.border_strong,
                _ => t.border,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: t.text_primary,
            border: Border {
                color: border_color,
                width: if selected { 1.5 } else { 1.0 },
                radius: Radius::new(12.0),
            },
            shadow: Shadow {
                color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.12 } else { 0.03 }),
                offset: Vector::new(0.0, 1.0),
                blur_radius: 4.0,
            },
            ..Default::default()
        }
    }
}

/// Native pill toggle switch styled with Claude terracotta active track and crisp white knob.
pub fn claude_toggler(mode: ThemeMode) -> impl Fn(&Theme, toggler::Status) -> toggler::Style {
    let t = tokens(mode);
    move |_, status| {
        let (is_on, hovered, disabled) = match status {
            toggler::Status::Active { is_toggled } => (is_toggled, false, false),
            toggler::Status::Hovered { is_toggled } => (is_toggled, true, false),
            toggler::Status::Disabled { is_toggled } => (is_toggled, false, true),
        };
        let bg = if disabled {
            t.bg_hover
        } else if is_on {
            if hovered {
                t.claude_accent_hover
            } else {
                t.claude_accent
            }
        } else if hovered {
            t.border_strong
        } else if mode == ThemeMode::Dark {
            rgb(0x46, 0x44, 0x3f)
        } else {
            rgb(0xd4, 0xce, 0xc2)
        };
        toggler::Style {
            background: Background::Color(bg),
            background_border_width: 0.0,
            background_border_color: Color::TRANSPARENT,
            foreground: Background::Color(Color::WHITE),
            foreground_border_width: 0.0,
            foreground_border_color: Color::TRANSPARENT,
            text_color: Some(t.text_primary),
            border_radius: None,
            padding_ratio: 0.13,
        }
    }
}

/// Warm terracotta-accented checkbox matching Settings & Extension forms.
pub fn claude_checkbox(mode: ThemeMode) -> impl Fn(&Theme, checkbox::Status) -> checkbox::Style {
    let t = tokens(mode);
    move |_, status| {
        let (checked, hovered) = match status {
            checkbox::Status::Active { is_checked } => (is_checked, false),
            checkbox::Status::Hovered { is_checked } => (is_checked, true),
            checkbox::Status::Disabled { is_checked } => (is_checked, false),
        };
        let bg = if checked {
            if hovered {
                t.claude_accent_hover
            } else {
                t.claude_accent
            }
        } else if hovered {
            t.bg_hover
        } else {
            t.bg_code
        };
        checkbox::Style {
            background: Background::Color(bg),
            icon_color: Color::WHITE,
            border: Border {
                color: if checked {
                    t.claude_accent
                } else if hovered {
                    t.border_strong
                } else {
                    t.border
                },
                width: 1.0,
                radius: Radius::new(5.0),
            },
            text_color: Some(t.text_primary),
        }
    }
}

pub fn secondary_button(mode: ThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Hovered => t.bg_hover,
            button::Status::Pressed => t.bg_active,
            _ => Color::TRANSPARENT,
        };
        let (fg, border_color) = match status {
            button::Status::Disabled => (t.text_muted, t.border_subtle),
            _ => (t.text_primary, t.border),
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::new(8.0),
            },
            ..Default::default()
        }
    }
}

pub fn ghost_button(
    mode: ThemeMode,
    active: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        if matches!(status, button::Status::Disabled) {
            return button::Style {
                background: Some(Background::Color(Color::TRANSPARENT)),
                text_color: t.text_muted,
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: Radius::new(7.0),
                },
                ..Default::default()
            };
        }
        let bg = if active {
            t.bg_active
        } else {
            match status {
                button::Status::Hovered => t.bg_hover,
                button::Status::Pressed => t.bg_active,
                _ => Color::TRANSPARENT,
            }
        };
        let fg = if active {
            t.text_primary
        } else {
            match status {
                button::Status::Hovered => t.text_primary,
                _ => t.text_secondary,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(7.0),
            },
            ..Default::default()
        }
    }
}

pub fn stop_circle_button(mode: ThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    move |_, status| {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => {
                if mode == ThemeMode::Dark {
                    rgb(0xd4, 0x5b, 0x49)
                } else {
                    rgb(0x8e, 0x31, 0x27)
                }
            }
            _ => t.error,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: Color::WHITE,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(17.0),
            },
            ..Default::default()
        }
    }
}

pub fn danger_button(mode: ThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    let border_c = Color { a: 0.38, ..t.error };
    move |_, status| {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => t.error,
            _ => t.error_soft,
        };
        let fg = match status {
            button::Status::Hovered | button::Status::Pressed => Color::WHITE,
            _ => t.error,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_c,
                width: 1.0,
                radius: Radius::new(8.0),
            },
            ..Default::default()
        }
    }
}

pub fn success_button(mode: ThemeMode) -> impl Fn(&Theme, button::Status) -> button::Style {
    let t = tokens(mode);
    let border_c = Color {
        a: 0.38,
        ..t.success
    };
    move |_, status| {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => t.success,
            _ => t.success_soft,
        };
        let fg = match status {
            button::Status::Hovered | button::Status::Pressed => {
                if mode == ThemeMode::Dark {
                    rgb(0x14, 0x22, 0x19)
                } else {
                    Color::WHITE
                }
            }
            _ => t.success,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: fg,
            border: Border {
                color: border_c,
                width: 1.0,
                radius: Radius::new(8.0),
            },
            ..Default::default()
        }
    }
}

// ── Inputs, Seamless Composer Editor, PickLists & Menus ─────────────────────

pub fn input_style(mode: ThemeMode) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    let t = tokens(mode);
    move |_, status| {
        let border_color = match status {
            text_input::Status::Focused { .. } => t.border_strong,
            text_input::Status::Hovered => t.border_strong,
            _ => t.border,
        };
        text_input::Style {
            background: Background::Color(t.bg_code),
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::new(8.0),
            },
            icon: t.text_muted,
            placeholder: t.text_muted,
            value: t.text_primary,
            selection: t.selection,
        }
    }
}

/// Seamless transparent input for embedding inside custom search pills.
pub fn borderless_input_style(
    mode: ThemeMode,
) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    let t = tokens(mode);
    move |_, _| text_input::Style {
        background: Background::Color(Color::TRANSPARENT),
        border: Border::default(),
        icon: t.text_muted,
        placeholder: t.text_muted,
        value: t.text_primary,
        selection: t.selection,
    }
}

/// Completely seamless, borderless multi-line editor embedded inside the
/// Composer card so there is NEVER a double-border rectangle.
pub fn composer_editor_style(
    mode: ThemeMode,
) -> impl Fn(&Theme, text_editor::Status) -> text_editor::Style {
    let t = tokens(mode);
    move |_, _| text_editor::Style {
        background: Background::Color(Color::TRANSPARENT),
        border: Border::default(),
        placeholder: t.text_muted,
        value: t.text_primary,
        selection: t.selection,
    }
}

pub fn editor_style(mode: ThemeMode) -> impl Fn(&Theme, text_editor::Status) -> text_editor::Style {
    let t = tokens(mode);
    move |_, status| {
        let border_color = match status {
            text_editor::Status::Focused { .. } => t.border_strong,
            text_editor::Status::Hovered => t.border,
            _ => t.border_subtle,
        };
        text_editor::Style {
            background: Background::Color(t.bg_code),
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::new(8.0),
            },
            placeholder: t.text_muted,
            value: t.text_primary,
            selection: t.selection,
        }
    }
}

/// Clean styled dropdown for Settings forms (matching `input_style` geometry).
pub fn form_pick_list_style(
    mode: ThemeMode,
) -> impl Fn(&Theme, pick_list::Status) -> pick_list::Style {
    let t = tokens(mode);
    move |_, status| {
        let border_color = match status {
            pick_list::Status::Hovered | pick_list::Status::Opened { .. } => t.border_strong,
            _ => t.border,
        };
        pick_list::Style {
            text_color: t.text_primary,
            placeholder_color: t.text_muted,
            handle_color: t.text_muted,
            background: Background::Color(t.bg_code),
            border: Border {
                color: border_color,
                width: 1.0,
                radius: Radius::new(8.0),
            },
        }
    }
}

/// Borderless quiet dropdown trigger matching the Composer bottom bar in LMCODE.
pub fn ghost_pick_list_style(
    mode: ThemeMode,
) -> impl Fn(&Theme, pick_list::Status) -> pick_list::Style {
    let t = tokens(mode);
    move |_, status| {
        let (bg, fg) = match status {
            pick_list::Status::Hovered | pick_list::Status::Opened { .. } => {
                (t.bg_hover, t.text_primary)
            }
            _ => (Color::TRANSPARENT, t.text_secondary),
        };
        pick_list::Style {
            text_color: fg,
            placeholder_color: t.text_muted,
            handle_color: t.text_muted,
            background: Background::Color(bg),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::new(7.0),
            },
        }
    }
}

/// Custom dropdown menu popup style so pick_list overlays match Dark/Light matte
/// charcoal surfaces instead of iced's default bright blue highlight.
pub fn pick_list_menu_style(mode: ThemeMode) -> impl Fn(&Theme) -> menu::Style {
    let t = tokens(mode);
    move |_| menu::Style {
        background: Background::Color(t.bg_elevated),
        border: Border {
            color: t.border_strong,
            width: 1.0,
            radius: Radius::new(10.0),
        },
        text_color: t.text_secondary,
        selected_text_color: t.text_primary,
        selected_background: Background::Color(t.bg_active),
        shadow: Shadow {
            color: rgba(0, 0, 0, if mode == ThemeMode::Dark { 0.45 } else { 0.14 }),
            offset: Vector::new(0.0, 8.0),
            blur_radius: 24.0,
        },
    }
}

pub fn subtle_scrollable(
    mode: ThemeMode,
) -> impl Fn(&Theme, scrollable::Status) -> scrollable::Style {
    let t = tokens(mode);
    move |theme, status| {
        let mut base = scrollable::default(theme, status);
        base.vertical_rail.background = Some(Background::Color(Color::TRANSPARENT));
        base.vertical_rail.scroller.background = Background::Color(t.border_strong);
        base.vertical_rail.scroller.border.radius = Radius::new(4.0);
        base.horizontal_rail.background = Some(Background::Color(Color::TRANSPARENT));
        base.horizontal_rail.scroller.background = Background::Color(t.border_strong);
        base.horizontal_rail.scroller.border.radius = Radius::new(4.0);
        base
    }
}
