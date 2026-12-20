//! Slim single-row conversation header matching LMCODE Desktop:
//! keeps chrome whisper-quiet so the transcript & composer hold the visual weight.

use iced::widget::{button, column, container, row, space, text};
use iced::{Alignment, Element, Length};
use lmcode_core::goal::GoalStatus;

use crate::state::{App, Message, RightPanel};
use crate::theme;
use crate::views::{center_pane_width, icons, short_dir_name, status_pill, truncate_display_width};

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let center_w = center_pane_width(app);
    let compact_tools = center_w < 840.0;
    let show_dir_actions = center_w >= 660.0;
    let title_cols = if center_w < 620.0 {
        16
    } else if center_w < 820.0 {
        24
    } else {
        34
    };

    let session_title = truncate_display_width(&app.snapshot.title, title_cols);
    let dir_name = short_dir_name(&app.snapshot.work_dir.display().to_string());
    let has_messages = !app.messages.is_empty();

    // Left: sidebar toggle + title (+ quiet project link during active session)
    let mut header_row = row![
        button(icons::icon(icons::PANEL_LEFT, 16.0, t.text_secondary))
            .padding([6, 7])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ToggleSidebar),
        text(session_title)
            .size(13.5)
            .wrapping(text::Wrapping::None)
            .color(t.text_primary),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if has_messages && show_dir_actions {
        header_row = header_row
            .push(
                button(
                    row![
                        icons::icon(icons::FOLDER, 12.5, t.text_muted),
                        text(truncate_display_width(&dir_name, 16))
                            .size(11.5)
                            .wrapping(text::Wrapping::None)
                            .color(t.text_muted),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .padding([4, 7])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::RevealInExplorer(app.snapshot.work_dir.clone())),
            )
            .push(
                button(text("VS Code").size(11).color(t.text_muted))
                    .padding([4, 6])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::OpenInVscode(app.snapshot.work_dir.clone())),
            );
    }

    header_row = header_row.push(space::horizontal());

    // Live parallel sessions pill (always visible even when sidebar is collapsed)
    let parallel_count = app.parallel_running_count();
    if parallel_count > 0 {
        let label = if parallel_count > 1 {
            format!("● {parallel_count} 并行任务")
        } else if !app.turn_running {
            "● 1 后台运行".to_string()
        } else {
            "● 运行中".to_string()
        };
        header_row = header_row.push(
            button(status_pill(
                label,
                t.claude_accent_soft,
                t.claude_accent,
                t.claude_accent,
            ))
            .padding([2, 3])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::TogglePanel(RightPanel::Tasks)),
        );
    }

    // Contextual conversation actions only when messages exist
    if has_messages {
        header_row = header_row
            .push(
                button(text("压缩").size(11.5).color(t.text_muted))
                    .padding([4, 7])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::CompactSession),
            )
            .push(
                button(text("撤销").size(11.5).color(t.text_muted))
                    .padding([4, 7])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::UndoTurn),
            )
            .push(
                button(text("导出").size(11.5).color(t.text_muted))
                    .padding([4, 7])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ExportSessionDialog),
            );
    }

    // Quiet monochrome tool triggers on right (automatically collapse labels on narrow panes)
    let git_badge =
        (!app.git_repo.changes.is_empty()).then(|| app.git_repo.changes.len().to_string());
    let tasks_running = app.running_tasks_count();
    let tasks_badge = (tasks_running > 0).then(|| tasks_running.to_string());
    let unread = app.unread_inbox_count();
    let inbox_badge = (unread > 0).then(|| unread.to_string());
    let term_badge = app.terminal_running.then(|| "●".to_string());

    header_row = header_row
        .push(tool_btn(
            app,
            icons::GIT_BRANCH,
            "Git",
            git_badge,
            RightPanel::GitReview,
            compact_tools,
        ))
        .push(tool_btn(
            app,
            icons::TERMINAL,
            "终端",
            term_badge,
            RightPanel::Terminal,
            compact_tools,
        ))
        .push(tool_btn(
            app,
            icons::CLOCK,
            "定时",
            None,
            RightPanel::Automations,
            compact_tools,
        ))
        .push(tool_btn(
            app,
            icons::LIST_TODO,
            "任务",
            tasks_badge,
            RightPanel::Tasks,
            compact_tools,
        ))
        .push(tool_btn(
            app,
            icons::INBOX,
            "收件箱",
            inbox_badge,
            RightPanel::Inbox,
            compact_tools,
        ))
        .push(tool_btn(
            app,
            icons::FILE_TEXT,
            "产物",
            None,
            RightPanel::Artifacts,
            compact_tools,
        ))
        .push(
            button(icons::icon(
                icons::TARGET,
                14.5,
                if app.snapshot.goal.is_some() {
                    t.success
                } else {
                    t.text_muted
                },
            ))
            .padding([6, 7])
            .style(theme::ghost_button(
                mode,
                app.goal_bar_open || app.snapshot.goal.is_some(),
            ))
            .on_press(Message::ToggleGoalBar),
        )
        .push(
            button(icons::icon(icons::NEW_WINDOW, 14.0, t.text_muted))
                .padding([6, 7])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::OpenNewWindow),
        )
        .push(
            button(icons::icon(icons::KEYBOARD, 14.5, t.text_muted))
                .padding([6, 7])
                .style(theme::ghost_button(
                    mode,
                    app.active_panel == Some(RightPanel::Shortcuts),
                ))
                .on_press(Message::TogglePanel(RightPanel::Shortcuts)),
        );

    let mut header_col = column![header_row].spacing(6);

    // Optional Active Goal strip (only shown when a Goal is running)
    if let Some(goal) = &app.snapshot.goal {
        let (bg, fg) = match goal.status {
            GoalStatus::Active => (t.success_soft, t.success),
            GoalStatus::Paused => (t.warning_soft, t.warning),
            GoalStatus::Blocked => (t.error_soft, t.error),
            GoalStatus::Complete => (t.accent_soft, t.accent),
        };
        let mut goal_strip = row![
            status_pill(format!("GOAL · {}", goal.status.as_str()), bg, fg, fg),
            text(truncate_display_width(&goal.objective, 52))
                .size(12)
                .color(t.text_primary)
                .width(Length::Fill),
            text(format!("{} 轮", goal.turns_used))
                .size(11)
                .font(theme::mono_font())
                .color(t.text_muted),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if goal.status == GoalStatus::Active {
            goal_strip = goal_strip.push(
                button(text("暂停").size(11.5))
                    .padding([3, 8])
                    .style(theme::secondary_button(mode))
                    .on_press(Message::UpdateGoalStatus(GoalStatus::Paused)),
            );
        } else if goal.status == GoalStatus::Paused {
            goal_strip = goal_strip.push(
                button(text("继续").size(11.5))
                    .padding([3, 8])
                    .style(theme::success_button(mode))
                    .on_press(Message::UpdateGoalStatus(GoalStatus::Active)),
            );
        }

        goal_strip = goal_strip
            .push(
                button(text("完成").size(11.5))
                    .padding([3, 8])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::UpdateGoalStatus(GoalStatus::Complete)),
            )
            .push(
                button(text("移除").size(11.5).color(t.error))
                    .padding([3, 8])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::CancelGoal),
            );

        header_col = header_col.push(
            container(goal_strip)
                .width(Length::Fill)
                .padding([6, 10])
                .style(theme::quiet_card(mode, 8.0)),
        );
    }

    container(header_col)
        .width(Length::Fill)
        .padding([7, 14])
        .style(theme::topbar_style(mode))
        .into()
}

fn tool_btn<'a>(
    app: &'a App,
    icon_bytes: &'static [u8],
    label: &'a str,
    badge: Option<String>,
    panel: RightPanel,
    compact: bool,
) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let active = app.active_panel == Some(panel);
    let fg = if active { t.text_primary } else { t.text_muted };

    let mut content = row![icons::icon(icon_bytes, 14.0, fg)]
        .spacing(4)
        .align_y(Alignment::Center);

    if !compact {
        content = content.push(text(label).size(11.5).color(fg));
    }

    if let Some(b) = badge {
        content = content.push(text(b).size(10.5).font(theme::mono_font()).color(t.warning));
    }

    button(content)
        .padding(if compact { [5, 6] } else { [5, 8] })
        .style(theme::ghost_button(mode, active))
        .on_press(Message::TogglePanel(panel))
        .into()
}
