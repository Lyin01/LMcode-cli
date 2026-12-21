//! Calm Claude Desktop conversation header:
//! left shows sidebar toggle + inline-editable session title;
//! right keeps only the 4 high-frequency workspace controls (`Git`, `终端`, `产物`, `···`)
//! plus a live parallel-tasks pill when background sessions are running.

use iced::widget::{button, column, container, row, space, text, text_input};
use iced::{Alignment, Element, Length};
use lmcode_core::goal::GoalStatus;

use crate::state::{App, INLINE_TITLE_INPUT_ID, Message, RightPanel};
use crate::theme;
use crate::views::{center_pane_width, icon_tooltip, icons, status_pill, truncate_display_width};

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let center_w = center_pane_width(app);
    let compact_tools = center_w < 700.0;
    let title_cols = if center_w < 500.0 {
        12
    } else if center_w < 580.0 {
        18
    } else if center_w < 820.0 {
        30
    } else {
        44
    };

    let sidebar_btn = icon_tooltip(
        button(icons::icon(icons::PANEL_LEFT, 16.0, t.text_secondary))
            .padding([6, 7])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ToggleSidebar),
        "切换侧边栏 (Ctrl+B)",
        mode,
    );

    let title_widget: Element<'_, Message> = if let Some(draft) = &app.inline_title_editing {
        let edit_w = (center_w - 220.0).clamp(120.0, 240.0);
        row![
            text_input("输入会话标题...", draft)
                .id(iced::widget::Id::new(INLINE_TITLE_INPUT_ID))
                .on_input(Message::InlineTitleChanged)
                .on_submit(Message::ConfirmInlineTitle)
                .size(13)
                .padding([4, 8])
                .width(Length::Fixed(edit_w))
                .style(theme::input_style(mode)),
            button(icons::icon(icons::CHECK, 13.5, t.success))
                .padding([4, 6])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::ConfirmInlineTitle),
            button(icons::icon(icons::CLOSE_X, 13.5, t.text_muted))
                .padding([4, 6])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::CancelInlineTitle),
        ]
        .spacing(4)
        .align_y(Alignment::Center)
        .into()
    } else {
        let can_rename = !app.snapshot.session_id.is_empty() && !app.turn_running;
        let session_title = truncate_display_width(&app.snapshot.title, title_cols);
        icon_tooltip(
            button(
                text(session_title)
                    .size(13.5)
                    .wrapping(text::Wrapping::None)
                    .color(t.text_primary),
            )
            .padding([4, 8])
            .style(theme::ghost_button(mode, false))
            .on_press_maybe(can_rename.then_some(Message::StartInlineTitleEdit)),
            if can_rename {
                "点击重命名当前对话"
            } else {
                "对话初始化或运行中暂不可重命名"
            },
            mode,
        )
    };

    let mut header_row = row![sidebar_btn, title_widget]
        .spacing(6)
        .align_y(Alignment::Center);

    header_row = header_row.push(space::horizontal());

    // Live parallel sessions pill (visible even when sidebar is collapsed)
    let parallel_count = app.parallel_running_count();
    if parallel_count > 0 {
        let label = if parallel_count > 1 {
            format!("● {parallel_count} 并行任务")
        } else if !app.turn_running {
            "● 1 后台运行".to_string()
        } else {
            "● 运行中".to_string()
        };
        header_row = header_row.push(icon_tooltip(
            button(status_pill(
                label,
                t.claude_accent_soft,
                t.claude_accent,
                t.claude_accent,
            ))
            .padding([2, 3])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::TogglePanel(RightPanel::Tasks)),
            "查看所有并行任务与后台会话",
            mode,
        ));
    }

    // Calm right-side triggers: [Git] [终端] [产物] [···]
    let git_badge =
        (!app.git_repo.changes.is_empty()).then(|| app.git_repo.changes.len().to_string());
    let term_badge = app.terminal_running.then(|| "●".to_string());
    let art_count = app.total_artifact_count();
    let art_badge = (art_count > 0).then(|| art_count.to_string());
    let unread = app.unread_inbox_count();

    let mut more_inner = row![icons::icon(
        icons::MORE_HORIZONTAL,
        15.0,
        if app.topbar_menu_open {
            t.text_primary
        } else {
            t.text_muted
        },
    )]
    .spacing(3)
    .align_y(Alignment::Center);
    if unread > 0 {
        more_inner = more_inner.push(text("●").size(8).color(t.claude_accent));
    }

    let more_btn = icon_tooltip(
        button(more_inner)
            .padding([5, 7])
            .style(theme::ghost_button(mode, app.topbar_menu_open))
            .on_press(Message::ToggleTopbarMenu),
        "更多操作（搜索、压缩、导出、任务、收件箱、定时）",
        mode,
    );

    let mut cmd_k_inner = row![icons::icon(icons::SEARCH, 13.0, t.text_muted)]
        .spacing(5)
        .align_y(Alignment::Center);
    if !compact_tools {
        cmd_k_inner = cmd_k_inner.push(
            text(if cfg!(target_os = "macos") {
                "⌘K"
            } else {
                "Ctrl+K"
            })
            .size(11)
            .font(theme::mono_font())
            .color(t.text_muted),
        );
    }
    let cmd_k_btn = icon_tooltip(
        button(cmd_k_inner)
            .padding(if compact_tools { [5, 7] } else { [5, 9] })
            .style(theme::subtle_chip_button(mode))
            .on_press(Message::OpenCommandPalette),
        "命令面板与全局检索 (Ctrl+K)",
        mode,
    );

    header_row = header_row
        .push(cmd_k_btn)
        .push(tool_btn(
            app,
            icons::GIT_BRANCH,
            "Git",
            git_badge,
            RightPanel::GitReview,
            compact_tools,
            "Git 审查与 Worktrees (Ctrl+Shift+G)",
        ))
        .push(tool_btn(
            app,
            icons::TERMINAL,
            "终端",
            term_badge,
            RightPanel::Terminal,
            compact_tools,
            "项目内嵌终端 (Ctrl+`)",
        ))
        .push(tool_btn(
            app,
            icons::FILE_TEXT,
            "产物",
            art_badge,
            RightPanel::Artifacts,
            compact_tools,
            "计划与对话产物 (Artifacts)",
        ))
        .push(more_btn);

    let mut header_col = column![header_row].spacing(6);

    // Optional Active Goal strip (only shown when a Goal is active)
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
        .padding([9, 16])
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
    tip: &'a str,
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

    icon_tooltip(
        button(content)
            .padding(if compact { [5, 6] } else { [5, 8] })
            .style(theme::ghost_button(mode, active))
            .on_press(Message::TogglePanel(panel)),
        tip,
        mode,
    )
}
