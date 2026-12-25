//! Top-level layout composer and shared UI building blocks for LMcode Native Desktop.

pub mod chat;
pub mod git_panel;
pub mod icons;
pub mod panels;
pub mod purge_panel;
pub mod remote_panel;
pub mod rsi_panel;
pub mod selectable;
pub mod settings;
pub mod sidebar;
pub mod topbar;

use std::cell::Cell;
use std::time::Duration;

use iced::widget::{
    Stack, button, column, container, markdown, rich_text, row, rule, scrollable, space, text,
    text_input, tooltip,
};
use iced::{Alignment, Border, Color, Element, Length, Padding, Pixels};
use lmcode_core::config::PermissionMode;

use crate::services::window_state::normalize_project_key;
use crate::state::{
    App, CMD_PALETTE_INPUT_ID, CMD_PALETTE_SCROLL_ID, ContextMenuState, Message, RightPanel,
};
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
            RightPanel::Artifacts => 520.0,
            RightPanel::GitReview | RightPanel::Settings | RightPanel::Purge | RightPanel::Rsi => {
                500.0
            }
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
    let is_fullscreen_settings = app.active_panel == Some(RightPanel::Settings);
    let (show_sidebar, drawer_width, _center_w) = layout_metrics(app);

    let base: Element<'_, Message> = if is_fullscreen_settings {
        container(settings::view_fullscreen(app))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::base_bg(mode))
            .into()
    } else {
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
                        .style(theme::terracotta_button(mode))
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
                RightPanel::Rsi => rsi_panel::view(app),
                RightPanel::Remote => remote_panel::view(app),
                RightPanel::Shortcuts => panels::view_shortcuts(app),
                RightPanel::Settings => settings::view_fullscreen(app),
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
    };

    let mut layers = Stack::new().push(base);

    // Floating top-center toast (zero vertical layout shift!)
    if let Some((toast_msg, is_error)) = &app.toast {
        let fg = if *is_error { t.error } else { t.text_primary };
        let dot_color = if *is_error { t.error } else { t.success };
        let toast_pill = container(
            row![
                text("●").size(9).color(dot_color),
                text(toast_msg.as_str()).size(12.5).color(fg),
                button(icons::icon(icons::CLOSE_X, 12.5, t.text_muted))
                    .padding([2, 4])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::DismissToast),
            ]
            .align_y(Alignment::Center)
            .spacing(8),
        )
        .max_width(560.0)
        .padding([8, 14])
        .style(theme::floating_toast_card(mode, *is_error));

        layers = layers.push(
            container(toast_pill)
                .width(Length::Fill)
                .padding(Padding {
                    top: if is_fullscreen_settings { 16.0 } else { 56.0 },
                    right: 24.0,
                    bottom: 0.0,
                    left: 24.0,
                })
                .center_x(Length::Fill),
        );
    }

    // Floating topbar `···` more-actions popover menu
    if app.topbar_menu_open && !is_fullscreen_settings {
        let backdrop = button(space())
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::transparent_backdrop_button())
            .on_press(Message::CloseTopbarMenu);
        let right_offset = if app.active_panel.is_some() {
            drawer_width + 16.0
        } else {
            16.0
        };
        let menu_layer = container(view_topbar_more_menu(app))
            .width(Length::Fill)
            .align_x(iced::alignment::Horizontal::Right)
            .padding(Padding {
                top: 48.0,
                right: right_offset,
                bottom: 0.0,
                left: 0.0,
            });
        layers = layers.push(backdrop).push(menu_layer);
    }

    // Drag-and-drop file attachment overlay
    if app.file_drag_hovered {
        let drop_card = container(
            column![
                icons::icon(icons::UPLOAD, 30.0, t.claude_accent),
                text("松开以附加文件或图片").size(16).color(t.text_primary),
                text("支持图片、PDF、Office 文档与源代码文件")
                    .size(12.5)
                    .color(t.text_muted),
            ]
            .spacing(8)
            .align_x(Alignment::Center),
        )
        .padding([28, 44])
        .style(theme::drop_zone_card(mode));

        layers = layers.push(
            container(drop_card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style(theme::overlay_scrim()),
        );
    }

    // `Ctrl+K` Command Palette modal (Claude Desktop quick switcher)
    if app.cmd_palette_open {
        layers = layers.push(view_command_palette(app));
    }

    // Right-click context menu (transcript copy / composer edit actions)
    if let Some(menu) = &app.context_menu {
        let backdrop = button(space())
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::transparent_backdrop_button())
            .on_press(Message::CloseContextMenu);
        let menu_anchor = container(view_context_menu(app, menu))
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(iced::alignment::Horizontal::Left)
            .align_y(iced::alignment::Vertical::Top)
            .padding(Padding {
                top: menu.y,
                right: 0.0,
                bottom: 0.0,
                left: menu.x,
            });
        layers = layers.push(backdrop).push(menu_anchor);
    }

    layers.width(Length::Fill).height(Length::Fill).into()
}

fn view_context_menu<'a>(app: &'a App, menu: &'a ContextMenuState) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let mut entries_col = column![].spacing(2).width(Length::Fill);
    for entry in &menu.entries {
        let mut r = row![
            text(entry.label.clone()).size(12.5).color(t.text_primary),
            space::horizontal(),
        ]
        .align_y(Alignment::Center)
        .width(Length::Fill);
        if !entry.shortcut.is_empty() {
            r = r.push(
                text(entry.shortcut)
                    .size(11)
                    .font(theme::mono_font())
                    .color(t.text_muted),
            );
        }
        entries_col = entries_col.push(
            button(r)
                .width(Length::Fill)
                .padding([6, 10])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::ContextMenuAction(entry.action.clone())),
        );
    }
    container(entries_col)
        .width(Length::Fixed(menu.width))
        .padding(6)
        .style(theme::popover_menu_card(mode))
        .into()
}

fn view_topbar_more_menu(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let unread = app.unread_inbox_count();
    let running = app.running_tasks_count();
    let dir_name = short_dir_name(&app.snapshot.work_dir.display().to_string());

    let menu_item = |icon_bytes: &'static [u8],
                     label: String,
                     shortcut: &'static str,
                     active: bool,
                     msg: Message|
     -> Element<'_, Message> {
        let fg = if active {
            t.claude_accent
        } else {
            t.text_primary
        };
        let mut r = row![
            icons::icon(
                icon_bytes,
                14.0,
                if active {
                    t.claude_accent
                } else {
                    t.text_muted
                },
            ),
            text(label).size(12.5).color(fg),
            space::horizontal(),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        if !shortcut.is_empty() {
            r = r.push(
                text(shortcut)
                    .size(11)
                    .font(theme::mono_font())
                    .color(t.text_muted),
            );
        }
        button(r)
            .width(Length::Fill)
            .padding([6, 10])
            .style(theme::ghost_button(mode, active))
            .on_press(msg)
            .into()
    };

    let inbox_label = if unread > 0 {
        format!("收件箱 ({unread})")
    } else {
        "收件箱".to_string()
    };
    let tasks_label = if running > 0 {
        format!("后台任务与子代理 ({running})")
    } else {
        "后台任务与子代理".to_string()
    };

    container(
        column![
            container(
                row![
                    icons::icon(icons::FOLDER, 12.5, t.text_muted),
                    text(truncate_display_width(&dir_name, 22))
                        .size(11.5)
                        .color(t.text_muted),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            )
            .padding([4, 10]),
            menu_item(
                icons::FOLDER_OPEN,
                "在资源管理器打开".to_string(),
                "",
                false,
                Message::RevealInExplorer(app.snapshot.work_dir.clone()),
            ),
            menu_item(
                icons::EXTERNAL_LINK,
                "在 VS Code 中打开".to_string(),
                "",
                false,
                Message::OpenInVscode(app.snapshot.work_dir.clone()),
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            menu_item(
                icons::SEARCH,
                "会话内搜索".to_string(),
                "Ctrl+F",
                app.chat_search_open,
                Message::OpenChatSearch,
            ),
            menu_item(
                icons::SPARKLES,
                "压缩上下文".to_string(),
                "/compact",
                false,
                Message::CompactSession,
            ),
            menu_item(
                icons::REFRESH_CW,
                "撤销上一轮".to_string(),
                "/undo",
                false,
                Message::UndoTurn,
            ),
            menu_item(
                icons::TARGET,
                "目标模式".to_string(),
                "/goal",
                app.goal_bar_open || app.snapshot.goal.is_some(),
                Message::ToggleGoalBar,
            ),
            menu_item(
                icons::DOWNLOAD,
                "导出会话 ZIP".to_string(),
                "/export",
                false,
                Message::ExportSessionDialog,
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            menu_item(
                icons::LIST_TODO,
                tasks_label,
                "",
                app.active_panel == Some(RightPanel::Tasks),
                Message::TogglePanel(RightPanel::Tasks),
            ),
            menu_item(
                icons::CLOCK,
                "定时自动化 (Cron)".to_string(),
                "",
                app.active_panel == Some(RightPanel::Automations),
                Message::TogglePanel(RightPanel::Automations),
            ),
            menu_item(
                icons::INBOX,
                inbox_label,
                "",
                app.active_panel == Some(RightPanel::Inbox),
                Message::TogglePanel(RightPanel::Inbox),
            ),
            menu_item(
                icons::NEW_WINDOW,
                "新建独立窗口".to_string(),
                "Ctrl+Shift+N",
                false,
                Message::OpenNewWindow,
            ),
            menu_item(
                icons::KEYBOARD,
                "快捷键速查".to_string(),
                "Ctrl+/",
                app.active_panel == Some(RightPanel::Shortcuts),
                Message::TogglePanel(RightPanel::Shortcuts),
            ),
        ]
        .spacing(2),
    )
    .width(Length::Fixed(242.0))
    .padding(6)
    .style(theme::popover_menu_card(mode))
    .into()
}

fn view_command_palette(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let items = app.filtered_palette_items();

    let search_bar = row![
        icons::icon(icons::SEARCH, 15.0, t.text_muted),
        text_input("搜索会话、切换模型或执行命令...", &app.cmd_palette_query)
            .id(iced::widget::Id::new(CMD_PALETTE_INPUT_ID))
            .on_input(Message::CommandPaletteQueryChanged)
            .on_submit(Message::CommandPaletteConfirm)
            .size(14)
            .padding([6, 4])
            .width(Length::Fill)
            .style(theme::borderless_input_style(mode)),
        status_pill("Esc".to_string(), t.bg_code, t.text_muted, t.border),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    let mut list = column![].spacing(2).width(Length::Fill);
    if items.is_empty() {
        list = list.push(
            container(
                text("没有匹配的命令、模型或会话")
                    .size(12.5)
                    .color(t.text_muted),
            )
            .padding([16, 12])
            .center_x(Length::Fill),
        );
    } else {
        for (idx, item) in items.into_iter().enumerate() {
            let selected = idx == app.cmd_palette_selected;
            list = list.push(
                button(
                    row![
                        column![
                            text(truncate_display_width(&item.label, 44))
                                .size(13)
                                .color(t.text_primary),
                            text(truncate_display_width(&item.subtitle, 48))
                                .size(11.5)
                                .color(t.text_muted),
                        ]
                        .spacing(1)
                        .width(Length::Fill),
                        text(item.badge)
                            .size(11)
                            .font(theme::mono_font())
                            .color(if selected {
                                t.claude_accent
                            } else {
                                t.text_muted
                            }),
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                )
                .width(Length::Fill)
                .padding([7, 10])
                .style(theme::ghost_button(mode, selected))
                .on_press(Message::CommandPaletteExecute(item.action)),
            );
        }
    }

    let modal = container(
        column![
            container(search_bar).padding([8, 14]),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            container(
                scrollable(container(list).padding(6))
                    .id(iced::widget::Id::new(CMD_PALETTE_SCROLL_ID))
                    .height(Length::Shrink)
                    .style(theme::subtle_scrollable(mode)),
            )
            .width(Length::Fill)
            .max_height(340.0),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            container(
                row![
                    text("↑↓ 选择 · Enter 执行 · Esc 关闭")
                        .size(11)
                        .color(t.text_muted),
                    space::horizontal(),
                    text("Ctrl+K")
                        .size(11)
                        .font(theme::mono_font())
                        .color(t.text_muted),
                ]
                .align_y(Alignment::Center),
            )
            .padding([7, 14]),
        ]
        .max_width(560.0),
    )
    .width(Length::Fixed(560.0))
    .style(theme::modal_card(mode));

    let scrim_backdrop = button(space())
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::transparent_backdrop_button())
        .on_press(Message::CloseCommandPalette);

    Stack::new()
        .push(
            container(scrim_backdrop)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::overlay_scrim()),
        )
        .push(
            container(modal)
                .width(Length::Fill)
                .padding(Padding {
                    top: 84.0,
                    right: 24.0,
                    bottom: 24.0,
                    left: 24.0,
                })
                .center_x(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

// ── Shared styling & formatting helpers ─────────────────────────────────────

pub fn icon_tooltip<'a>(
    content: impl Into<Element<'a, Message>>,
    label: impl text::IntoFragment<'a>,
    mode: ThemeMode,
) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(label).size(11.5))
            .padding([4, 8])
            .style(theme::tooltip_card(mode)),
        tooltip::Position::Bottom,
    )
    .delay(Duration::from_millis(450))
    .into()
}

pub fn markdown_settings(mode: ThemeMode, font_scale: f32) -> markdown::Settings {
    let t = theme::tokens(mode);
    let scale = font_scale.clamp(0.85, 1.25);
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
    let mut settings = markdown::Settings::with_text_size(15.0 * scale, style);
    settings.code_size = Pixels(12.5 * scale);
    settings.h1_size = Pixels(22.0 * scale);
    settings.h2_size = Pixels(18.5 * scale);
    settings.h3_size = Pixels(16.0 * scale);
    settings.h4_size = Pixels(14.5 * scale);
    settings.h5_size = Pixels(13.5 * scale);
    settings.h6_size = Pixels(13.0 * scale);
    settings.spacing = Pixels(11.0);
    settings
}

/// Custom Claude Desktop Markdown viewer with sleek syntax-highlighted code
/// cards, language badges, per-block Copy buttons (`"复制"` / `"已复制 ✓"`),
/// and warm hairline rules.
pub struct ChatMarkdownViewer<'a> {
    pub mode: ThemeMode,
    pub copied_key: Option<&'a str>,
    pub key_prefix: String,
    /// Token bumped by the app to clear any in-widget text selection.
    pub clear_seq: u64,
    /// Ordinal counter for code blocks inside this message (avoids hashing
    /// full code-block bodies on every redraw frame).
    pub code_block_seq: Cell<usize>,
}

impl<'a> markdown::Viewer<'a, Message> for ChatMarkdownViewer<'a> {
    fn on_link_click(url: markdown::Uri) -> Message {
        Message::OpenUrl(url.to_string())
    }

    fn paragraph(
        &self,
        settings: markdown::Settings,
        text: &markdown::Text,
    ) -> Element<'a, Message> {
        selectable::SelectableRich::new(text.spans(settings.style).to_vec())
            .size(settings.text_size)
            .on_link_click(Self::on_link_click)
            .clear_seq(self.clear_seq)
            .into()
    }

    fn heading(
        &self,
        settings: markdown::Settings,
        level: &'a markdown::HeadingLevel,
        text_content: &'a markdown::Text,
        index: usize,
    ) -> Element<'a, Message> {
        let size = match level {
            markdown::HeadingLevel::H1 => settings.h1_size,
            markdown::HeadingLevel::H2 => settings.h2_size,
            markdown::HeadingLevel::H3 => settings.h3_size,
            markdown::HeadingLevel::H4 => settings.h4_size,
            markdown::HeadingLevel::H5 => settings.h5_size,
            markdown::HeadingLevel::H6 => settings.h6_size,
        };
        let bold_font = iced::Font {
            weight: iced::font::Weight::Bold,
            ..settings.style.font
        };
        container(
            selectable::SelectableRich::new(text_content.spans(settings.style).to_vec())
                .on_link_click(Self::on_link_click)
                .font(bold_font)
                .size(size)
                .clear_seq(self.clear_seq),
        )
        .padding(Padding {
            top: if index > 0 {
                settings.text_size.0 / 2.0
            } else {
                0.0
            },
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        })
        .into()
    }

    fn image(
        &self,
        settings: markdown::Settings,
        url: &'a markdown::Uri,
        title: &'a str,
        alt: &markdown::Text,
    ) -> Element<'a, Message> {
        let t = theme::tokens(self.mode);
        let alt_spans = alt.spans(settings.style);
        let label: Element<'a, Message> = if !title.trim().is_empty() {
            text(title).size(12.5).color(t.link).into()
        } else if !alt_spans.is_empty() {
            // Keep non-capturing `rich_text` inside the outer `button` so clicks
            // on image chips with alt text are never swallowed by `SelectableRich`.
            rich_text(alt_spans).size(12.5).into()
        } else {
            text(truncate_display_width(url, 48))
                .size(12.5)
                .color(t.link)
                .into()
        };
        button(
            row![
                icons::icon(icons::IMAGE, 13.5, t.link),
                label,
                icons::icon(icons::EXTERNAL_LINK, 11.5, t.text_muted),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([6, 10])
        .style(theme::subtle_chip_button(self.mode))
        .on_press(Message::OpenUrl(url.to_string()))
        .into()
    }

    fn code_block(
        &self,
        settings: markdown::Settings,
        language: Option<&'a str>,
        code: &'a str,
        lines: &'a [markdown::Text],
    ) -> Element<'a, Message> {
        let block_idx = self.code_block_seq.get();
        self.code_block_seq.set(block_idx + 1);
        let copy_key = format!("{}-cb-{block_idx}", self.key_prefix);
        let is_copied = self.copied_key.is_some_and(|k| k == copy_key);
        let lang_label = language
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("code");

        let copy_fg = if is_copied {
            Color::from_rgb(
                0x6f as f32 / 255.0,
                0xbf as f32 / 255.0,
                0x8b as f32 / 255.0,
            )
        } else {
            Color::from_rgb(
                0xb8 as f32 / 255.0,
                0xb4 as f32 / 255.0,
                0xaa as f32 / 255.0,
            )
        };
        let copy_icon = if is_copied { icons::CHECK } else { icons::COPY };
        let copy_text = if is_copied { "已复制" } else { "复制" };

        let header = container(
            row![
                text(lang_label)
                    .size(11.5)
                    .font(theme::mono_font())
                    .color(Color::from_rgb(
                        0xb8 as f32 / 255.0,
                        0xb4 as f32 / 255.0,
                        0xaa as f32 / 255.0,
                    )),
                space::horizontal(),
                button(
                    row![
                        icons::icon(copy_icon, 11.5, copy_fg),
                        text(copy_text).size(11).color(copy_fg),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                )
                .padding([2, 7])
                .style(theme::ghost_button(ThemeMode::Dark, false))
                .on_press(Message::CopyWithKey(copy_key, code.to_string())),
            ]
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([5, 12])
        .style(theme::code_block_header(self.mode));

        let code_lines = column(lines.iter().map(|line| {
            let spans = line.spans(settings.style);
            if spans.is_empty() {
                text(" ")
                    .font(settings.style.code_block_font)
                    .size(settings.code_size)
                    .into()
            } else {
                selectable::SelectableRich::new(spans.to_vec())
                    .on_link_click(Self::on_link_click)
                    .font(settings.style.code_block_font)
                    .size(settings.code_size)
                    .clear_seq(self.clear_seq)
                    .into()
            }
        }))
        .spacing(2);

        let body = scrollable(container(code_lines).padding([10, 14]))
            .direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::new().width(5).scroller_width(5),
            ))
            .style(theme::subtle_scrollable(ThemeMode::Dark));

        container(column![header, body].width(Length::Fill))
            .width(Length::Fill)
            .style(theme::code_block_card(self.mode))
            .into()
    }

    fn quote(
        &self,
        settings: markdown::Settings,
        contents: &'a [markdown::Item],
    ) -> Element<'a, Message> {
        container(
            row![
                rule::vertical(3).style(theme::quote_bar_rule(self.mode)),
                container(markdown::items(self, settings, contents)).width(Length::Fill),
            ]
            .height(Length::Shrink)
            .spacing(10),
        )
        .width(Length::Fill)
        .padding([8, 12])
        .style(theme::quiet_card(self.mode, 8.0))
        .into()
    }

    fn table(
        &self,
        settings: markdown::Settings,
        columns: &'a [markdown::Column],
        rows: &'a [markdown::Row],
    ) -> Element<'a, Message> {
        container(markdown::table(self, settings, columns, rows))
            .width(Length::Fill)
            .padding([6, 8])
            .style(theme::quiet_card(self.mode, 10.0))
            .into()
    }

    fn rule(&self, _settings: markdown::Settings) -> Element<'a, Message> {
        container(rule::horizontal(1).style(theme::subtle_rule(self.mode)))
            .padding([6, 0])
            .width(Length::Fill)
            .into()
    }
}

pub fn render_markdown<'a>(
    app: &'a App,
    content: &'a markdown::Content,
    key_prefix: String,
) -> Element<'a, Message> {
    let copied_key = app
        .copied_feedback
        .as_ref()
        .filter(|(_, at)| at.elapsed() < Duration::from_secs(2))
        .map(|(k, _)| k.as_str());
    let viewer = ChatMarkdownViewer {
        mode: app.theme_mode,
        copied_key,
        key_prefix,
        clear_seq: app.text_clear_seq,
        code_block_seq: Cell::new(0),
    };
    markdown::view_with(
        content.items(),
        markdown_settings(app.theme_mode, app.persisted.font_scale),
        &viewer,
    )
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
    let soft_border = Color {
        a: border.a.min(0.24),
        ..border
    };
    container(text(label).size(11).color(fg))
        .padding([2, 7])
        .style(theme::badge_style(bg, fg, soft_border))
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
    relative_time_label_at(iso, chrono::Utc::now())
}

pub fn relative_time_label_at(iso: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return iso.chars().take(10).collect();
    };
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
        let label = if path.trim().is_empty() {
            "选择项目".to_string()
        } else {
            truncate_display_width(&short_dir_name(&path), 18)
        };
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
