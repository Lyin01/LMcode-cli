//! Remaining feature panels: Project Terminal, Extensions (MCP + Skills),
//! Memory Browser, Automations (Cron), Background Tasks & Subagents, Inbox,
//! Plan Artifacts, and Keyboard Shortcuts reference.

use iced::widget::{
    button, checkbox, column, container, row, rule, scrollable, space, text, text_input,
};
use iced::{Alignment, Element, Length};
use lmcode_core::mcp_manager::McpStatus;

use crate::state::{App, ExtensionsTab, Message, TERMINAL_SCROLL_ID, TasksTab};
use crate::theme;
use crate::views::{
    icons, render_markdown, status_pill, tab_chip, truncate_chars, truncate_multiline,
};

// ── 1. Project Terminal ─────────────────────────────────────────────────────

pub fn view_terminal(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let toolbar = row![
        if app.terminal_running {
            status_pill("运行中".to_string(), t.success_soft, t.success, t.success)
        } else {
            status_pill("未启动".to_string(), t.accent_soft, t.text_muted, t.border)
        },
        space::horizontal(),
        if app.terminal_running {
            button(text("终止").size(12))
                .padding([4, 10])
                .style(theme::danger_button(mode))
                .on_press(Message::TerminalStop)
        } else {
            button(text("启动终端").size(12))
                .padding([4, 10])
                .style(theme::terracotta_button(mode))
                .on_press(Message::TerminalStart)
        },
        button(text("清屏").size(12))
            .padding([4, 10])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::TerminalClear),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let output_body = if app.terminal_output.is_empty() {
        "点击「启动终端」或在下方输入命令并回车执行（运行目录自动同步当前项目）。"
    } else {
        app.terminal_output.as_str()
    };

    let console = container(
        scrollable(
            text(output_body)
                .size(12)
                .font(theme::mono_font())
                .color(t.text_secondary),
        )
        .id(iced::widget::Id::new(TERMINAL_SCROLL_ID))
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode)),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .padding(10)
    .style(theme::code_box(mode));

    let input_row = row![
        text_input("输入命令并按 Enter 执行...", &app.terminal_input)
            .on_input(Message::TerminalInputChanged)
            .on_submit(Message::TerminalSendInput)
            .font(theme::mono_font())
            .padding([6, 10])
            .size(12.5)
            .style(theme::input_style(mode))
            .width(Length::Fill),
        button(text("执行").size(12.5))
            .padding([6, 12])
            .style(theme::terracotta_button(mode))
            .on_press(Message::TerminalSendInput),
    ]
    .spacing(6);

    column![toolbar, console, input_row]
        .spacing(10)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

// ── 2. Extensions (MCP Servers & Skills) ────────────────────────────────────

pub fn view_extensions(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;

    let tabs = row![
        tab_chip(
            "MCP 服务",
            app.extensions_tab == ExtensionsTab::Mcp,
            mode,
            Message::SetExtensionsTab(ExtensionsTab::Mcp),
        ),
        tab_chip(
            "技能 Skills",
            app.extensions_tab == ExtensionsTab::Skills,
            mode,
            Message::SetExtensionsTab(ExtensionsTab::Skills),
        ),
    ]
    .spacing(6);

    let body = match app.extensions_tab {
        ExtensionsTab::Mcp => view_mcp_tab(app),
        ExtensionsTab::Skills => view_skills_tab(app),
    };

    column![
        tabs,
        rule::horizontal(1).style(theme::subtle_rule(mode)),
        body
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn view_mcp_tab(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let install_form = container(
        column![
            text("安装新 MCP 服务器 (stdio 或 Streamable HTTP)")
                .size(12.5)
                .color(t.text_primary),
            text_input("名称（如 filesystem）", &app.mcp_new_name)
                .on_input(Message::McpNewNameChanged)
                .padding([5, 9])
                .size(12)
                .style(theme::input_style(mode)),
            row![
                text_input("命令（如 npx）", &app.mcp_new_command)
                    .on_input(Message::McpNewCommandChanged)
                    .padding([5, 9])
                    .size(12)
                    .style(theme::input_style(mode))
                    .width(Length::FillPortion(1)),
                text_input("参数（空格分隔）", &app.mcp_new_args)
                    .on_input(Message::McpNewArgsChanged)
                    .padding([5, 9])
                    .size(12)
                    .style(theme::input_style(mode))
                    .width(Length::FillPortion(2)),
            ]
            .spacing(6),
            text_input("或远程 HTTP URL（https://...）", &app.mcp_new_url)
                .on_input(Message::McpNewUrlChanged)
                .padding([5, 9])
                .size(12)
                .style(theme::input_style(mode)),
            button(text("安装并连接").size(12))
                .padding([5, 12])
                .style(theme::terracotta_button(mode))
                .on_press(Message::McpInstall),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(10)
    .style(theme::surface_card(mode, 8.0));

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.mcp_servers.is_empty() {
        list = list.push(
            text("~/.lmcode/mcp.json 中暂无已配置的 MCP 服务器。")
                .size(12)
                .color(t.text_muted),
        );
    } else {
        for srv in &app.mcp_servers {
            let (lbl, bg, fg, is_running) = match srv.status {
                McpStatus::Connected => ("已连接", t.success_soft, t.success, true),
                McpStatus::Disabled => ("已停用", t.accent_soft, t.text_muted, false),
                McpStatus::Failed => ("连接失败", t.error_soft, t.error, false),
            };
            let mut card = column![
                row![
                    text(srv.name.as_str())
                        .size(13)
                        .font(theme::mono_font())
                        .color(t.text_primary),
                    status_pill(lbl.to_string(), bg, fg, fg),
                    space::horizontal(),
                    button(text(if is_running { "停用" } else { "启动" }).size(11.5))
                        .padding([3, 8])
                        .style(theme::secondary_button(mode))
                        .on_press(Message::McpToggle(srv.name.clone(), !is_running)),
                    button(text("卸载").size(11.5))
                        .padding([3, 8])
                        .style(theme::danger_button(mode))
                        .on_press(Message::McpUninstall(srv.name.clone())),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
                text(format!("已注册工具：{} 个", srv.tools.len()))
                    .size(11.5)
                    .color(t.text_muted),
            ]
            .spacing(4);

            if let Some(err) = &srv.error {
                card = card.push(text(truncate_chars(err, 160)).size(11.5).color(t.error));
            }

            list = list.push(
                container(card)
                    .width(Length::Fill)
                    .padding(10)
                    .style(theme::surface_card(mode, 8.0)),
            );
        }
    }

    column![
        install_form,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn view_skills_tab(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let args_bar = text_input("可选：附带给技能的参数或说明...", &app.skill_args_draft)
        .on_input(Message::SkillArgsChanged)
        .padding([6, 10])
        .size(12.5)
        .style(theme::input_style(mode));

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.skills.is_empty() {
        list = list.push(text("未发现可用技能。").size(12.5).color(t.text_muted));
    } else {
        for sk in &app.skills {
            list = list.push(
                container(
                    column![
                        row![
                            text(sk.name.as_str())
                                .size(13)
                                .font(theme::mono_font())
                                .color(t.text_primary),
                            space::horizontal(),
                            button(text("立即触发").size(11.5))
                                .padding([3, 10])
                                .style(theme::terracotta_button(mode))
                                .on_press(Message::ActivateSkill(sk.name.clone())),
                        ]
                        .align_y(Alignment::Center),
                        text(truncate_chars(&sk.description, 160))
                            .size(12)
                            .color(t.text_secondary),
                    ]
                    .spacing(4),
                )
                .width(Length::Fill)
                .padding(10)
                .style(theme::surface_card(mode, 8.0)),
            );
        }
    }

    column![
        args_bar,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

// ── 3. Memory Browser ───────────────────────────────────────────────────────

pub fn view_memory(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut search_input_row = row![
        icons::icon(icons::SEARCH, 13.0, t.text_muted),
        text_input("按关键词检索跨会话记忆...", &app.memo_search)
            .on_input(Message::MemoSearchChanged)
            .on_submit(Message::SearchMemos)
            .padding([5, 4])
            .size(12.5)
            .style(theme::borderless_input_style(mode))
            .width(Length::Fill),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    if !app.memo_search.is_empty() {
        search_input_row = search_input_row.push(
            button(icons::icon(icons::CLOSE_X, 12.0, t.text_muted))
                .padding([2, 4])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::MemoSearchChanged(String::new())),
        );
    }

    let search_bar = row![
        container(search_input_row)
            .width(Length::Fill)
            .padding([2, 10])
            .style(theme::search_pill_box(mode)),
        button(text("搜索").size(12))
            .padding([6, 12])
            .style(theme::terracotta_button(mode))
            .on_press(Message::SearchMemos),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.memos.is_empty() {
        list = list.push(
            text("暂无匹配的记忆条目（~/.lmcode/memory/memos.sqlite）。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        for memo in &app.memos {
            let mut card = column![
                row![
                    text(truncate_chars(&memo.user_need, 42))
                        .size(13)
                        .color(t.text_primary),
                    space::horizontal(),
                    button(text("删除").size(11))
                        .padding([2, 7])
                        .style(theme::danger_button(mode))
                        .on_press(Message::DeleteMemo(memo.id.clone())),
                ]
                .align_y(Alignment::Center),
                text(truncate_chars(&memo.outcome, 180))
                    .size(12)
                    .color(t.text_secondary),
            ]
            .spacing(5);

            if !memo.what_worked.trim().is_empty() {
                card = card.push(
                    text(format!(
                        "有效经验：{}",
                        truncate_chars(&memo.what_worked, 140)
                    ))
                    .size(11.5)
                    .color(t.success),
                );
            }
            if !memo.tags.is_empty() {
                card = card.push(
                    text(format!("#{}", memo.tags.join("  #")))
                        .size(11)
                        .font(theme::mono_font())
                        .color(t.text_muted),
                );
            }

            list = list.push(
                container(card)
                    .width(Length::Fill)
                    .padding(10)
                    .style(theme::surface_card(mode, 8.0)),
            );
        }
    }

    column![
        search_bar,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

// ── 4. Automations (Cron) ───────────────────────────────────────────────────

pub fn view_automations(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let form = container(
        column![
            text("创建定时自动化任务 (5 字段 Cron)")
                .size(13)
                .color(t.text_primary),
            text_input(
                "Cron 表达式（如 0 9 * * 1-5 或 */30 * * * *）",
                &app.cron_expr_input
            )
            .on_input(Message::CronExprChanged)
            .font(theme::mono_font())
            .padding([6, 9])
            .size(12)
            .style(theme::input_style(mode)),
            text_input("到期后自动发送给 Agent 的提示词...", &app.cron_prompt_input)
                .on_input(Message::CronPromptChanged)
                .on_submit(Message::CreateCronTask)
                .padding([6, 9])
                .size(12.5)
                .style(theme::input_style(mode)),
            row![
                checkbox(app.cron_recurring)
                    .label("循环执行（取消勾选则仅触发一次）")
                    .on_toggle(Message::CronRecurringToggled)
                    .size(16.0)
                    .text_size(12)
                    .style(theme::claude_checkbox(mode)),
                space::horizontal(),
                button(text("创建任务").size(12))
                    .padding([6, 14])
                    .style(theme::terracotta_button(mode))
                    .on_press(Message::CreateCronTask),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(10)
    .style(theme::surface_card(mode, 8.0));

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.cron_tasks.is_empty() {
        list = list.push(text("暂无定时任务。").size(12.5).color(t.text_muted));
    } else {
        for task in &app.cron_tasks {
            list = list.push(
                container(
                    column![
                        row![
                            status_pill(
                                task.cron.clone(),
                                t.accent_soft,
                                t.text_primary,
                                t.border,
                            ),
                            text(if task.is_recurring() { "循环" } else { "单次" })
                                .size(11.5)
                                .color(t.text_muted),
                            space::horizontal(),
                            button(text("删除").size(11.5))
                                .padding([2, 8])
                                .style(theme::danger_button(mode))
                                .on_press(Message::DeleteCronTask(task.id.clone())),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                        text(task.prompt.as_str()).size(12.5).color(t.text_secondary),
                    ]
                    .spacing(6),
                )
                .width(Length::Fill)
                .padding(10)
                .style(theme::surface_card(mode, 8.0)),
            );
        }
    }

    column![
        form,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

// ── 5. Background Tasks & Subagents ─────────────────────────────────────────

pub fn view_tasks(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let tabs = row![
        tab_chip(
            "后台任务",
            app.tasks_tab == TasksTab::Background,
            mode,
            Message::SetTasksTab(TasksTab::Background),
        ),
        tab_chip(
            "子代理记录",
            app.tasks_tab == TasksTab::Subagents,
            mode,
            Message::SetTasksTab(TasksTab::Subagents),
        ),
    ]
    .spacing(6);

    let mut list = column![].spacing(8).width(Length::Fill);

    match app.tasks_tab {
        TasksTab::Background => {
            let parallel = app.parallel_sessions_summary();
            if !parallel.is_empty() {
                list = list.push(
                    row![
                        text(format!("并行会话 ({})", parallel.len()))
                            .size(12)
                            .color(t.text_secondary),
                        space::horizontal(),
                        button(text("+ 新建窗口").size(11.5).color(t.claude_accent))
                            .padding([2, 8])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::OpenNewWindow),
                    ]
                    .align_y(Alignment::Center),
                );
                for ps in parallel {
                    let (badge, bg, fg) = match ps.activity {
                        crate::state::SessionActivity::Running => {
                            ("运行中", t.claude_accent_soft, t.claude_accent)
                        }
                        crate::state::SessionActivity::WaitingApproval => {
                            ("待审批", t.warning_soft, t.warning)
                        }
                        crate::state::SessionActivity::WaitingQuestion => {
                            ("待回复", t.warning_soft, t.warning)
                        }
                        crate::state::SessionActivity::CompletedUnread => {
                            ("已完成", t.success_soft, t.success)
                        }
                        crate::state::SessionActivity::FailedUnread => {
                            ("失败", t.error_soft, t.error)
                        }
                    };
                    let mut action_row = row![
                        status_pill(badge.to_string(), bg, fg, fg),
                        text(truncate_chars(&ps.title, 26))
                            .size(12.5)
                            .color(t.text_primary),
                        space::horizontal(),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center);

                    if !ps.is_focused {
                        action_row = action_row.push(
                            button(text("切换").size(11.5))
                                .padding([2, 8])
                                .style(theme::secondary_button(mode))
                                .on_press(Message::ResumeSession(
                                    ps.work_dir.clone(),
                                    ps.session_id.clone(),
                                )),
                        );
                    }
                    if ps.activity.is_active() {
                        action_row = action_row.push(
                            button(text("停止").size(11.5))
                                .padding([2, 8])
                                .style(theme::danger_button(mode))
                                .on_press(Message::CancelSessionTurn(ps.session_id)),
                        );
                    }
                    list = list.push(
                        container(
                            column![
                                action_row,
                                text(format!(
                                    "{} · {}",
                                    crate::views::short_dir_name(
                                        &ps.work_dir.display().to_string()
                                    ),
                                    ps.model
                                ))
                                .size(11)
                                .font(theme::mono_font())
                                .color(t.text_muted),
                            ]
                            .spacing(4),
                        )
                        .width(Length::Fill)
                        .padding(10)
                        .style(theme::surface_card(mode, 8.0)),
                    );
                }
                list = list.push(rule::horizontal(1).style(theme::subtle_rule(mode)));
            }

            if app.tasks.is_empty() {
                list = list.push(
                    text("暂无后台 Shell 命令任务（受 Windows Job Object 托管，退出自动回收进程树；支持同窗多会话并行与 Ctrl+Shift+N 多窗口并行）。")
                        .size(12)
                        .color(t.text_muted),
                );
            } else {
                for task in &app.tasks {
                    let running = !task.status.is_terminal();
                    let (bg, fg) = if running {
                        (t.warning_soft, t.warning)
                    } else if task.exit_code == Some(0) {
                        (t.success_soft, t.success)
                    } else {
                        (t.error_soft, t.error)
                    };
                    let mut card = column![
                        row![
                            status_pill(task.status.as_str().to_string(), bg, fg, fg),
                            text(truncate_chars(&task.description, 32))
                                .size(12.5)
                                .font(theme::mono_font())
                                .color(t.text_primary),
                            space::horizontal(),
                            if running {
                                Element::from(
                                    button(text("终止").size(11.5))
                                        .padding([2, 8])
                                        .style(theme::danger_button(mode))
                                        .on_press(Message::StopBackgroundTask(task.id.clone())),
                                )
                            } else {
                                let exit_label = match task.exit_code {
                                    Some(code) => format!("exit {code}"),
                                    None => "已结束".to_string(),
                                };
                                status_pill(exit_label, t.bg_code, t.text_muted, t.border)
                            },
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    ]
                    .spacing(6);

                    if !task.output.trim().is_empty() {
                        card = card.push(
                            container(
                                text(truncate_multiline(&task.output, 600))
                                    .size(11.5)
                                    .font(theme::mono_font())
                                    .color(t.text_secondary),
                            )
                            .width(Length::Fill)
                            .padding(6)
                            .style(theme::code_box(mode)),
                        );
                    }

                    list = list.push(
                        container(card)
                            .width(Length::Fill)
                            .padding(10)
                            .style(theme::surface_card(mode, 8.0)),
                    );
                }
            }
        }
        TasksTab::Subagents => {
            if app.subagents.is_empty() {
                list = list.push(
                    text("暂无子代理 / 狼群执行记录。")
                        .size(12.5)
                        .color(t.text_muted),
                );
            } else {
                for run in &app.subagents {
                    let (bg, fg) = match run.status.as_str() {
                        "running" => (t.warning_soft, t.warning),
                        "done" => (t.success_soft, t.success),
                        _ => (t.error_soft, t.error),
                    };
                    list = list.push(
                        container(
                            column![
                                row![
                                    status_pill(
                                        run.profile.clone(),
                                        t.accent_soft,
                                        t.text_primary,
                                        t.border
                                    ),
                                    status_pill(run.status.clone(), bg, fg, fg),
                                    space::horizontal(),
                                ]
                                .spacing(6),
                                text(run.prompt_summary.as_str())
                                    .size(12)
                                    .color(t.text_secondary),
                            ]
                            .spacing(6),
                        )
                        .width(Length::Fill)
                        .padding(10)
                        .style(theme::surface_card(mode, 8.0)),
                    );
                }
            }
        }
    }

    column![
        tabs,
        rule::horizontal(1).style(theme::subtle_rule(mode)),
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

// ── 6. Inbox ────────────────────────────────────────────────────────────────

pub fn view_inbox(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let unread = app.unread_inbox_count();

    let mut header = row![
        text(format!("共 {} 条通知", app.inbox.len()))
            .size(12)
            .color(t.text_muted),
        space::horizontal(),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    if unread > 0 {
        header = header.push(
            button(text("全部已读").size(12))
                .padding([4, 10])
                .style(theme::secondary_button(mode))
                .on_press(Message::MarkAllInboxRead),
        );
    }
    if !app.inbox.is_empty() {
        header = header.push(
            button(text("清空全部").size(12))
                .padding([4, 10])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::ClearInbox),
        );
    }

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.inbox.is_empty() {
        list = list.push(
            text("收件箱为空。定时任务与后台并行任务通知会显示在这里。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        for item in &app.inbox {
            let mut footer_row = row![].spacing(6).align_y(Alignment::Center);
            if let (Some(sid), Some(wd)) = (&item.session_id, &item.work_dir) {
                footer_row = footer_row.push(
                    button(
                        row![
                            text("跳转会话").size(11.5).color(t.claude_accent),
                            icons::icon(icons::EXTERNAL_LINK, 11.0, t.claude_accent),
                        ]
                        .spacing(4)
                        .align_y(Alignment::Center),
                    )
                    .padding([3, 9])
                    .style(theme::claude_pill_button(mode, true))
                    .on_press(Message::JumpToInboxSession(wd.clone(), sid.clone())),
                );
            }
            if !item.read {
                footer_row = footer_row.push(
                    button(text("标为已读").size(11))
                        .padding([3, 8])
                        .style(theme::secondary_button(mode))
                        .on_press(Message::MarkInboxRead(item.id.clone())),
                );
            }

            list = list.push(
                container(
                    column![
                        row![
                            text(if item.read { "○ " } else { "● " })
                                .size(11)
                                .color(if item.read { t.text_muted } else { t.success }),
                            text(item.title.as_str()).size(13).color(t.text_primary),
                            space::horizontal(),
                            text(item.created_at.as_str())
                                .size(11)
                                .font(theme::mono_font())
                                .color(t.text_muted),
                        ]
                        .align_y(Alignment::Center),
                        text(item.body.as_str()).size(12).color(t.text_secondary),
                        footer_row,
                    ]
                    .spacing(6),
                )
                .width(Length::Fill)
                .padding(10)
                .style(theme::surface_card(mode, 8.0)),
            );
        }
    }

    column![
        header,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

// ── 7. Artifacts (Chat Code/HTML/SVG Artifacts + Plan Markdown Files) ───────

pub fn view_artifacts(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut list = column![].spacing(4).width(Length::Fill);
    if app.chat_artifacts.is_empty() && app.artifacts.is_empty() {
        list = list.push(
            text("当前对话与 ~/.lmcode/plans/ 均暂无产物。Agent 生成 HTML、SVG 或完整代码片段后会自动出现在这里。")
                .size(12)
                .color(t.text_muted),
        );
    } else {
        if !app.chat_artifacts.is_empty() {
            list = list.push(
                container(
                    text(format!("本对话产物 ({})", app.chat_artifacts.len()))
                        .size(11)
                        .color(t.text_muted),
                )
                .padding([2, 6]),
            );
            for art in &app.chat_artifacts {
                let active = app.selected_chat_artifact_id.as_deref() == Some(art.id.as_str());
                list = list.push(
                    button(
                        row![
                            icons::icon(
                                icons::CODE,
                                12.5,
                                if active {
                                    t.claude_accent
                                } else {
                                    t.text_muted
                                },
                            ),
                            text(truncate_chars(&art.title, 28))
                                .size(12.5)
                                .color(if active {
                                    t.text_primary
                                } else {
                                    t.text_secondary
                                }),
                            space::horizontal(),
                            status_pill(
                                art.language.to_uppercase(),
                                t.accent_soft,
                                t.text_muted,
                                t.border,
                            ),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center)
                        .width(Length::Fill),
                    )
                    .width(Length::Fill)
                    .padding([5, 8])
                    .style(theme::ghost_button(mode, active))
                    .on_press(Message::OpenChatArtifact(art.id.clone())),
                );
            }
        }
        if !app.artifacts.is_empty() {
            list = list.push(
                container(
                    text(format!("计划文档 ({})", app.artifacts.len()))
                        .size(11)
                        .color(t.text_muted),
                )
                .padding([6, 6]),
            );
            for art in &app.artifacts {
                let active = app.selected_artifact_id.as_deref() == Some(art.id.as_str());
                list = list.push(
                    button(
                        row![
                            icons::icon(icons::FILE_TEXT, 12.5, t.text_muted),
                            text(art.name.as_str())
                                .size(12.5)
                                .font(theme::mono_font())
                                .color(if active {
                                    t.text_primary
                                } else {
                                    t.text_secondary
                                }),
                            space::horizontal(),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([5, 8])
                    .style(theme::ghost_button(mode, active))
                    .on_press(Message::SelectArtifact(art.id.clone())),
                );
            }
        }
    }

    let list_box = container(
        scrollable(list)
            .height(Length::Fixed(148.0))
            .style(theme::subtle_scrollable(mode)),
    )
    .width(Length::Fill)
    .padding(6)
    .style(theme::code_box(mode));

    let selected_chat = app
        .selected_chat_artifact_id
        .as_deref()
        .and_then(|id| app.chat_artifacts.iter().find(|a| a.id == id));
    let selected_plan_path = app
        .selected_artifact_id
        .as_deref()
        .and_then(|id| app.artifacts.iter().find(|a| a.id == id))
        .map(|a| a.path.clone());

    let has_selection = selected_chat.is_some() || selected_plan_path.is_some();

    let preview: Element<'_, Message> = if has_selection {
        let copied = app.is_copied("artifact-source");
        let title_label = selected_chat
            .map(|a| a.title.as_str())
            .unwrap_or("Markdown 预览");
        let show_toolbar_copy =
            app.artifact_show_source || selected_chat.is_none_or(|a| a.is_markdown());
        let mut actions_row = row![
            button(
                row![
                    icons::icon(
                        if app.artifact_show_source {
                            icons::EYE
                        } else {
                            icons::CODE
                        },
                        12.0,
                        t.text_secondary,
                    ),
                    text(if app.artifact_show_source {
                        "渲染"
                    } else {
                        "源码"
                    })
                    .size(11.5)
                    .color(t.text_secondary),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            )
            .padding([4, 8])
            .style(theme::ghost_button(mode, app.artifact_show_source))
            .on_press(Message::ToggleArtifactSourceView),
        ]
        .spacing(5)
        .align_y(Alignment::Center);

        if show_toolbar_copy {
            actions_row = actions_row.push(
                button(
                    row![
                        icons::icon(
                            if copied { icons::CHECK } else { icons::COPY },
                            12.0,
                            if copied { t.success } else { t.text_secondary },
                        ),
                        text(if copied { "已复制" } else { "复制" })
                            .size(11.5)
                            .color(if copied { t.success } else { t.text_secondary }),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                )
                .padding([4, 8])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::CopyArtifactSource),
            );
        }

        if selected_chat.is_some_and(|a| a.is_web_previewable()) {
            actions_row = actions_row.push(
                button(
                    row![
                        icons::icon(icons::EXTERNAL_LINK, 12.0, t.claude_accent),
                        text("浏览器预览").size(11.5).color(t.claude_accent),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                )
                .padding([4, 9])
                .style(theme::claude_pill_button(mode, true))
                .on_press(Message::OpenArtifactInBrowser),
            );
        } else if let Some(art_path) = selected_plan_path {
            actions_row = actions_row.push(
                button(text("外部打开").size(11.5))
                    .padding([4, 9])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::OpenLocalPath(art_path)),
            );
        }

        actions_row = actions_row.push(space::horizontal()).push(
            button(text("另存为").size(11.5))
                .padding([4, 9])
                .style(theme::secondary_button(mode))
                .on_press(Message::SaveArtifactAs),
        );

        let toolbar = column![
            text(truncate_chars(title_label, 38))
                .size(12.5)
                .color(t.text_primary),
            actions_row,
        ]
        .spacing(6)
        .width(Length::Fill);

        let body_view: Element<'_, Message> = if app.artifact_show_source {
            scrollable(
                text(app.artifact_raw.as_str())
                    .size(12)
                    .font(theme::mono_font())
                    .color(t.text_secondary),
            )
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode))
            .into()
        } else {
            scrollable(render_markdown(
                app,
                &app.artifact_markdown,
                "artifact".to_string(),
            ))
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode))
            .into()
        };

        column![
            toolbar,
            container(body_view)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(10)
                .style(theme::surface_card(mode, 10.0)),
        ]
        .spacing(6)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    } else {
        container(
            text("点击上方产物或对话中的产物卡片即可查看代码、预览并导出。")
                .size(12)
                .color(t.text_muted),
        )
        .padding(14)
        .into()
    };

    column![list_box, preview]
        .spacing(10)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

// ── 8. Keyboard Shortcuts Reference ─────────────────────────────────────────

pub fn view_shortcuts(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let items: &[(&str, &str)] = &[
        ("Ctrl + K", "命令面板：速切会话、模型与所有常用操作"),
        ("Ctrl + F", "在当前对话中搜索消息与工具输出"),
        ("Enter / Ctrl+Enter", "发送消息 / 运行中追问 (Steer)"),
        ("Shift + Enter", "输入框内换行"),
        (
            "Ctrl + V / Ctrl + Shift + V",
            "智能粘贴（剪贴板有图自动附加图片，否则粘贴文本）",
        ),
        ("↑ / ↓（空输入框）", "翻阅历史提问 / 上下选择斜杠命令"),
        ("Ctrl + B", "显示 / 隐藏左侧边栏"),
        ("Ctrl + N", "新建对话（后台运行中的会话保持并行不中断）"),
        ("Ctrl + Shift + N", "新建独立桌面窗口（多窗口并行执行任务）"),
        ("Ctrl + ,", "打开设置面板"),
        ("Ctrl + Shift + G", "切换 Git 审查与 Worktrees 面板"),
        ("Ctrl + `", "切换项目内嵌终端"),
        ("Ctrl + /", "打开快捷键速查表"),
        ("Esc", "关闭弹窗与抽屉 / 中断当前生成"),
        ("Ctrl + Shift + L", "全局热键：唤起并聚焦 LMCODE 窗口"),
        ("Ctrl + Shift + M", "全局热键：最小化 LMCODE 窗口"),
    ];

    let mut col = column![].spacing(6).width(Length::Fill);
    for (keys, desc) in items {
        col = col.push(
            container(
                row![
                    status_pill(
                        (*keys).to_string(),
                        t.bg_code,
                        t.text_primary,
                        t.border_strong,
                    ),
                    text(*desc)
                        .size(12.5)
                        .color(t.text_secondary)
                        .width(Length::Fill),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([7, 10])
            .style(theme::surface_card(mode, 7.0)),
        );
    }

    scrollable(col)
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode))
        .into()
}
