//! Remaining feature panels: Project Terminal, Extensions (MCP + Skills),
//! Memory Browser, Automations (Cron), Background Tasks & Subagents, Inbox,
//! Plan Artifacts, and Keyboard Shortcuts reference.

use iced::widget::{
    button, checkbox, column, container, markdown, row, rule, scrollable, space, text, text_input,
};
use iced::{Alignment, Element, Length};
use lmcode_core::mcp_manager::McpStatus;

use crate::state::{App, ExtensionsTab, Message, TERMINAL_SCROLL_ID, TasksTab};
use crate::theme;
use crate::views::{markdown_settings, status_pill, tab_chip, truncate_chars, truncate_multiline};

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
                .style(theme::primary_button(mode))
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
            .style(theme::primary_button(mode))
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
                .style(theme::primary_button(mode))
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
                                .style(theme::primary_button(mode))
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

    let search_bar = row![
        text_input("按关键词检索跨会话记忆...", &app.memo_search)
            .on_input(Message::MemoSearchChanged)
            .on_submit(Message::SearchMemos)
            .padding([6, 10])
            .size(12.5)
            .style(theme::input_style(mode))
            .width(Length::Fill),
        button(text("搜索").size(12))
            .padding([6, 12])
            .style(theme::primary_button(mode))
            .on_press(Message::SearchMemos),
    ]
    .spacing(6);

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
                    .text_size(12),
                space::horizontal(),
                button(text("创建任务").size(12))
                    .padding([5, 12])
                    .style(theme::primary_button(mode))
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
                                button(text("终止").size(11.5))
                                    .padding([2, 8])
                                    .style(theme::danger_button(mode))
                                    .on_press(Message::StopBackgroundTask(task.id.clone()))
                            } else {
                                button(text(format!("exit {:?}", task.exit_code)).size(11))
                                    .padding([2, 6])
                                    .style(theme::ghost_button(mode, false))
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

    let header = row![
        text(format!("共 {} 条通知", app.inbox.len()))
            .size(12)
            .color(t.text_muted),
        space::horizontal(),
        button(text("清空全部").size(12))
            .padding([4, 10])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ClearInbox),
    ]
    .align_y(Alignment::Center);

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.inbox.is_empty() {
        list = list.push(
            text("收件箱为空。定时任务与长任务通知会显示在这里。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        for item in &app.inbox {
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
                        if !item.read {
                            row![
                                button(text("标为已读").size(11))
                                    .padding([2, 8])
                                    .style(theme::secondary_button(mode))
                                    .on_press(Message::MarkInboxRead(item.id.clone())),
                            ]
                        } else {
                            row![]
                        },
                    ]
                    .spacing(5),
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

// ── 7. Plan Artifacts ───────────────────────────────────────────────────────

pub fn view_artifacts(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut list = column![].spacing(4).width(Length::Fill);
    if app.artifacts.is_empty() {
        list = list.push(
            text("~/.lmcode/plans/ 下暂无计划产物文档。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        for art in &app.artifacts {
            let active = app.selected_artifact_id.as_deref() == Some(art.id.as_str());
            list = list.push(
                button(row![
                    text(art.name.as_str())
                        .size(12.5)
                        .font(theme::mono_font())
                        .color(if active {
                            t.text_primary
                        } else {
                            t.text_secondary
                        }),
                    space::horizontal(),
                ])
                .width(Length::Fill)
                .padding([5, 8])
                .style(theme::ghost_button(mode, active))
                .on_press(Message::SelectArtifact(art.id.clone())),
            );
        }
    }

    let list_box = container(
        scrollable(list)
            .height(Length::Fixed(140.0))
            .style(theme::subtle_scrollable(mode)),
    )
    .width(Length::Fill)
    .padding(6)
    .style(theme::code_box(mode));

    let selected_path = app
        .selected_artifact_id
        .as_deref()
        .and_then(|id| app.artifacts.iter().find(|a| a.id == id))
        .map(|a| a.path.clone());

    let preview: Element<'_, Message> = if let Some(art_path) = selected_path {
        column![
            row![
                text("Markdown 预览").size(12).color(t.text_muted),
                space::horizontal(),
                button(text("外部打开").size(11.5))
                    .padding([4, 10])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::OpenLocalPath(art_path)),
                button(text("另存为...").size(11.5))
                    .padding([4, 10])
                    .style(theme::secondary_button(mode))
                    .on_press(Message::SaveArtifactAs),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            container(
                scrollable(
                    markdown::view(app.artifact_markdown.items(), markdown_settings(mode))
                        .map(|uri| Message::OpenUrl(uri.to_string())),
                )
                .height(Length::Fill)
                .style(theme::subtle_scrollable(mode)),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(10)
            .style(theme::surface_card(mode, 8.0)),
        ]
        .spacing(6)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    } else {
        container(
            text("点击上方产物即可预览 Markdown 并导出。")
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
        ("Enter / Ctrl+Enter", "发送消息 / 运行中追问 (Steer)"),
        ("Shift + Enter", "输入框内换行"),
        ("Ctrl + Shift + V", "粘贴剪贴板截图作为图片附件"),
        ("Ctrl + B", "显示 / 隐藏左侧边栏"),
        ("Ctrl + N", "新建对话（后台运行中的会话保持并行不中断）"),
        ("Ctrl + Shift + N", "新建独立桌面窗口（多窗口并行执行任务）"),
        ("Ctrl + ,", "打开设置面板"),
        ("Ctrl + Shift + G", "切换 Git 审查与 Worktrees 面板"),
        ("Ctrl + `", "切换项目内嵌终端"),
        ("Ctrl + /", "打开快捷键速查表"),
        ("Esc", "取消当前运行 / 关闭右侧抽屉"),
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
                    text(*desc).size(12.5).color(t.text_secondary),
                    space::horizontal(),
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
