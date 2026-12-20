//! Top-level layout composer and shared UI building blocks for LMcode Native Desktop.

pub mod chat;
pub mod git_panel;
pub mod icons;
pub mod panels;
pub mod purge_panel;
pub mod remote_panel;
pub mod settings;
pub mod sidebar;
pub mod topbar;

use iced::widget::{button, column, container, markdown, row, rule, space, text, text_input};
use iced::{Alignment, Border, Color, Element, Length, Padding};
use lmcode_core::config::PermissionMode;

use crate::services::window_state::normalize_project_key;
use crate::state::{App, Message, RightPanel};
use crate::theme::{self, ThemeMode};

const SIDEBAR_WIDTH: f32 = 258.0;

/// Compute responsive layout geometry so the center chat workbench NEVER gets
/// squished below 420px on narrow windows (920px–1120px) when a drawer opens.
pub fn layout_metrics(app: &App) -> (bool, f32, f32) {
    let win_w = app.persisted.window_width.max(920.0);
    let has_drawer = app.active_panel.is_some();
    let show_sidebar = app.sidebar_open && !(has_drawer && win_w < 1040.0);
    let sidebar_w = if show_sidebar { SIDEBAR_WIDTH } else { 0.0 };
    let drawer_w = if let Some(panel) = app.active_panel {
        let desired: f32 = match panel {
            RightPanel::GitReview | RightPanel::Settings | RightPanel::Purge => 500.0,
            _ => 410.0,
        };
        let max_for_center = (win_w - sidebar_w - 440.0).max(340.0);
        desired.min(max_for_center).max(340.0)
    } else {
        0.0
    };
    let center_w = (win_w - sidebar_w - drawer_w).max(360.0);
    (show_sidebar, drawer_w, center_w)
}

pub fn center_pane_width(app: &App) -> f32 {
    layout_metrics(app).2
}

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let (show_sidebar, drawer_width, _center_w) = layout_metrics(app);

    let mut main_row = row![].width(Length::Fill).height(Length::Fill);

    if show_sidebar {
        main_row = main_row
            .push(sidebar::view(app))
            .push(rule::vertical(1).style(theme::subtle_rule(mode)));
    }

    let mut center_col = column![
        topbar::view(app),
        rule::horizontal(1).style(theme::subtle_rule(mode)),
    ]
    .width(Length::Fill)
    .height(Length::Fill);

    if let Some((toast_msg, is_error)) = &app.toast {
        let (bg, fg, border_c) = if *is_error {
            (t.error_soft, t.error, t.error)
        } else {
            (t.success_soft, t.success, t.success)
        };
        let toast_bar = container(
            row![
                text(toast_msg.as_str())
                    .size(12.5)
                    .color(fg)
                    .width(Length::Fill),
                button(icons::icon(icons::CLOSE_X, 13.0, fg))
                    .padding([3, 5])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::DismissToast),
            ]
            .align_y(Alignment::Center)
            .spacing(8),
        )
        .width(Length::Fill)
        .padding([7, 14])
        .style(theme::badge_style(bg, fg, border_c));

        center_col = center_col.push(container(toast_bar).padding([8, 18]));
    }

    if app.goal_bar_open {
        let goal_bar = container(
            row![
                icons::icon(icons::TARGET, 15.0, t.warning),
                text("目标模式").size(12.5).color(t.warning),
                text_input("输入本会话要持续达成的目标...", &app.goal_draft)
                    .on_input(Message::GoalDraftChanged)
                    .on_submit(Message::CreateGoal)
                    .padding([6, 10])
                    .size(13)
                    .style(theme::input_style(mode))
                    .width(Length::Fill),
                button(text("启动目标").size(12.5))
                    .padding([6, 12])
                    .style(theme::primary_button(mode))
                    .on_press(Message::CreateGoal),
                button(icons::icon(icons::CLOSE_X, 14.0, t.text_muted))
                    .padding([5, 7])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ToggleGoalBar),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([8, 18])
        .style(theme::quiet_card(mode, 0.0));

        center_col = center_col.push(goal_bar);
    }

    center_col = center_col.push(chat::view(app));

    main_row = main_row.push(
        container(center_col)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::base_bg(mode)),
    );

    if let Some(panel) = app.active_panel {
        let body: Element<'_, Message> = match panel {
            RightPanel::GitReview => git_panel::view(app),
            RightPanel::Terminal => panels::view_terminal(app),
            RightPanel::Extensions => panels::view_extensions(app),
            RightPanel::Memory => panels::view_memory(app),
            RightPanel::Automations => panels::view_automations(app),
            RightPanel::Tasks => panels::view_tasks(app),
            RightPanel::Inbox => panels::view_inbox(app),
            RightPanel::Artifacts => panels::view_artifacts(app),
            RightPanel::Purge => purge_panel::view(app),
            RightPanel::Remote => remote_panel::view(app),
            RightPanel::Settings => settings::view(app),
            RightPanel::Shortcuts => panels::view_shortcuts(app),
        };

        let drawer_header = container(
            row![
                text(panel.title()).size(14).color(t.text_primary),
                space::horizontal(),
                button(icons::icon(icons::CLOSE_X, 15.0, t.text_muted))
                    .padding([5, 6])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ClosePanel),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([11, 16]);

        let drawer = container(
            column![
                drawer_header,
                rule::horizontal(1).style(theme::subtle_rule(mode)),
                container(body)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .padding(14),
            ]
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .width(Length::Fixed(drawer_width))
        .height(Length::Fill)
        .style(theme::drawer_style(mode));

        main_row = main_row
            .push(rule::vertical(1).style(theme::subtle_rule(mode)))
            .push(drawer);
    }

    container(main_row)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::base_bg(mode))
        .into()
}

// ── Shared styling & formatting helpers ─────────────────────────────────────

pub fn markdown_settings(mode: ThemeMode) -> markdown::Settings {
    let t = theme::tokens(mode);
    let style = markdown::Style {
        font: theme::ui_font(),
        inline_code_highlight: markdown::Highlight {
            background: t.bg_code.into(),
            border: Border {
                color: t.border_subtle,
                width: 1.0,
                radius: 4.0.into(),
            },
        },
        inline_code_padding: Padding::from([1, 5]),
        inline_code_color: t.text_primary,
        inline_code_font: theme::mono_font(),
        code_block_font: theme::mono_font(),
        link_color: t.link,
    };
    markdown::Settings::with_text_size(14.5, style)
}

pub fn tab_chip<'a>(
    label: &'a str,
    active: bool,
    mode: ThemeMode,
    msg: Message,
) -> Element<'a, Message> {
    let t = theme::tokens(mode);
    let label_color = if active { t.text_primary } else { t.text_muted };
    button(text(label).size(12).color(label_color))
        .padding([4, 9])
        .style(theme::ghost_button(mode, active))
        .on_press(msg)
        .into()
}

pub fn status_pill<'a>(label: String, bg: Color, fg: Color, border: Color) -> Element<'a, Message> {
    container(text(label).size(11).color(fg))
        .padding([2, 7])
        .style(theme::badge_style(bg, fg, border))
        .into()
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let clean = s.replace('\r', "").replace('\n', " ");
    let mut chars = clean.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Truncate to a visual column budget (ASCII = 1 col, CJK/wide = 2 cols).
pub fn truncate_display_width(s: &str, max_cols: usize) -> String {
    let clean = s.replace('\r', "").replace('\n', " ");
    let mut out = String::new();
    let mut cols = 0usize;
    let mut truncated = false;
    for ch in clean.chars() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if cols + w > max_cols {
            truncated = true;
            break;
        }
        out.push(ch);
        cols += w;
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Truncate long multiline text (tool args/output, background logs) while preserving newlines.
pub fn truncate_multiline(s: &str, max_chars: usize) -> String {
    let clean = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut chars = clean.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}\n… (已截断)")
    } else {
        collected
    }
}

pub fn short_dir_name(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return path.to_string();
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

pub fn format_tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

pub fn relative_time_label(iso: &str) -> String {
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return iso.chars().take(10).collect();
    };
    let now = chrono::Utc::now();
    let diff = now.signed_duration_since(parsed.with_timezone(&chrono::Utc));
    let mins = diff.num_minutes();
    if mins < 1 {
        "刚刚".to_string()
    } else if mins < 60 {
        format!("{mins} 分钟")
    } else if diff.num_hours() < 24 {
        format!("{} 小时", diff.num_hours())
    } else if diff.num_days() < 30 {
        format!("{} 天", diff.num_days())
    } else {
        parsed.format("%m/%d").to_string()
    }
}

#[derive(Debug, Clone, Eq)]
pub struct ProjectChoice {
    pub path: String,
    pub label: String,
}

impl PartialEq for ProjectChoice {
    fn eq(&self, other: &Self) -> bool {
        normalize_project_key(&self.path) == normalize_project_key(&other.path)
    }
}

impl ProjectChoice {
    pub fn from_path(path: String) -> Self {
        let label = truncate_display_width(&short_dir_name(&path), 18);
        Self { path, label }
    }
}

impl std::fmt::Display for ProjectChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingChoice(pub &'static str);

impl ThinkingChoice {
    pub const ALL: [ThinkingChoice; 5] = [
        ThinkingChoice("off"),
        ThinkingChoice("low"),
        ThinkingChoice("medium"),
        ThinkingChoice("high"),
        ThinkingChoice("max"),
    ];

    pub fn from_str(level: &str) -> Self {
        match level.trim().to_ascii_lowercase().as_str() {
            "low" | "minimal" => Self("low"),
            "medium" | "med" => Self("medium"),
            "high" => Self("high"),
            "max" | "xhigh" => Self("max"),
            _ => Self("off"),
        }
    }
}

impl std::fmt::Display for ThinkingChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            "max" => write!(f, "思考 · 最大"),
            "high" => write!(f, "思考 · 高"),
            "medium" => write!(f, "思考 · 中"),
            "low" => write!(f, "思考 · 低"),
            _ => write!(f, "思考 · 关"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionChoice(pub PermissionMode);

impl PermissionChoice {
    pub const ALL: [PermissionChoice; 3] = [
        PermissionChoice(PermissionMode::Manual),
        PermissionChoice(PermissionMode::Auto),
        PermissionChoice(PermissionMode::Yolo),
    ];
}

impl std::fmt::Display for PermissionChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            PermissionMode::Manual => write!(f, "手动"),
            PermissionMode::Auto => write!(f, "自动"),
            PermissionMode::Yolo => write!(f, "YOLO"),
        }
    }
}
