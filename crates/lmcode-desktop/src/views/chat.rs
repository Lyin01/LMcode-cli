//! Center chat workbench: serene Welcome screen with integrated composer &
//! "欢迎回来" briefing, GPU-rendered streaming markdown transcript, collapsible
//! thinking/tool cards, inline approval & ask-user cards, and slash palette.

use std::path::PathBuf;

use iced::widget::{
    button, column, container, image, markdown, pick_list, row, scrollable, space, text,
    text_editor, text_input,
};
use iced::{Alignment, Element, Length, keyboard};

use crate::runtime::ModelChoice;
use crate::state::{
    App, CHAT_SCROLL_ID, ChatEntry, Message, PendingApproval, PendingQuestionState,
};
use crate::theme;
use crate::views::{
    PermissionChoice, ProjectChoice, ThinkingChoice, center_pane_width, format_tokens, icons,
    markdown_settings, relative_time_label, short_dir_name, status_pill, truncate_chars,
    truncate_display_width, truncate_multiline,
};

const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/plan", "切换 Plan 只读规划模式"),
    ("/compact", "压缩当前上下文并保留核心记忆"),
    ("/undo", "撤销上一轮对话"),
    ("/goal", "打开目标模式"),
    ("/git", "打开 Git 审查与 Worktrees"),
    ("/terminal", "打开项目内嵌终端"),
    ("/mcp", "管理 MCP 服务器与技能"),
    ("/memory", "搜索与管理跨会话记忆库"),
    ("/purge", "打开 LMD Purge 清洗面板"),
    ("/remote", "开启局域网远程连接"),
    ("/settings", "打开供应商/模型/安全设置"),
    ("/export", "导出当前会话为 ZIP 归档"),
    ("/clear", "新建空白对话"),
];

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let is_welcome = app.messages.is_empty()
        && !app.turn_running
        && app.pending_approval.is_none()
        && app.pending_question.is_none();

    if is_welcome {
        return view_welcome(app);
    }

    let mut transcript = column![].spacing(16).width(Length::Fill);

    for (idx, entry) in app.messages.iter().enumerate() {
        transcript = transcript.push(view_entry(app, idx, entry));
    }

    if app.turn_running {
        let banner_text = app
            .retry_banner
            .as_deref()
            .unwrap_or("Agent 正在思考与执行工具...");
        transcript = transcript.push(
            container(
                row![
                    status_pill("运行中".to_string(), t.warning_soft, t.warning, t.warning),
                    text(banner_text).size(12.5).color(t.text_secondary),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .padding([8, 12])
            .style(theme::quiet_card(mode, 10.0)),
        );
    }

    if let Some(approval) = &app.pending_approval {
        transcript = transcript.push(view_approval_card(app, approval));
    }

    if let Some(question) = &app.pending_question {
        transcript = transcript.push(view_question_card(app, question));
    }

    let centered_transcript = container(transcript)
        .max_width(820.0)
        .width(Length::Fill)
        .padding([22, 24]);

    let scroll = scrollable(container(centered_transcript).center_x(Length::Fill))
        .id(iced::widget::Id::new(CHAT_SCROLL_ID))
        .on_scroll(Message::ChatScrolled)
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode));

    let mut bottom_stack = column![].spacing(6).width(Length::Fill);

    if !app.chat_stick_to_bottom {
        bottom_stack = bottom_stack.push(
            container(
                button(
                    text(if app.turn_running {
                        "↓ 跟随最新输出"
                    } else {
                        "↓ 回到底部"
                    })
                    .size(11.5)
                    .color(t.text_primary),
                )
                .padding([4, 12])
                .style(theme::secondary_button(mode))
                .on_press(Message::ScrollToBottom),
            )
            .center_x(Length::Fill),
        );
    }

    bottom_stack = bottom_stack.push(
        container(
            container(view_composer(app))
                .max_width(820.0)
                .width(Length::Fill),
        )
        .center_x(Length::Fill)
        .padding([6, 24]),
    );

    column![scroll, bottom_stack]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn view_welcome(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let hour = chrono::Local::now()
        .format("%H")
        .to_string()
        .parse::<u32>()
        .unwrap_or(12);
    let greeting = if hour < 6 {
        "夜深了，今天想做什么？"
    } else if hour < 12 {
        "早上好，今天想做什么？"
    } else if hour < 18 {
        "下午好，今天想做什么？"
    } else {
        "晚上好，今天想做什么？"
    };

    let mut content = column![
        text(greeting).size(26).color(t.text_primary),
        view_composer(app),
    ]
    .spacing(18)
    .max_width(780.0)
    .width(Length::Fill);

    // "欢迎回来" recent sessions briefing card (faithful to screenshot!)
    if !app.sessions.is_empty() {
        let mut recent_list = column![
            row![
                text("欢迎回来").size(12.5).color(t.text_secondary),
                space::horizontal(),
                text(format!("共 {} 个会话", app.sessions.len()))
                    .size(11.5)
                    .font(theme::mono_font())
                    .color(t.text_muted),
            ]
            .padding([0, 6])
            .align_y(Alignment::Center),
        ]
        .spacing(4);

        for s in app.sessions.iter().take(4) {
            let title = s
                .title
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or("新对话");
            let dir_short = if s.work_dir.trim().is_empty() {
                "未关联项目".to_string()
            } else {
                short_dir_name(&s.work_dir)
            };
            let ts = relative_time_label(&s.updated_at);

            recent_list = recent_list.push(
                button(
                    row![
                        text("•").size(14).color(t.text_muted),
                        text(truncate_chars(title, 40))
                            .size(13)
                            .color(t.text_primary),
                        space::horizontal(),
                        text(format!("{dir_short} · {ts}"))
                            .size(11.5)
                            .color(t.text_muted),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                )
                .width(Length::Fill)
                .padding([7, 8])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::ResumeSession(
                    PathBuf::from(&s.work_dir),
                    s.id.clone(),
                )),
            );
        }

        content = content.push(
            container(recent_list)
                .width(Length::Fill)
                .padding([12, 12])
                .style(theme::quiet_card(mode, 12.0)),
        );
    }

    content = content.push(
        container(
            text("Agent 默认只在所选工作区内操作，需要额外权限时会向你确认。")
                .size(11.5)
                .color(t.text_muted),
        )
        .padding([4, 0])
        .center_x(Length::Fill),
    );

    scrollable(
        container(content)
            .width(Length::Fill)
            .padding([86, 28])
            .center_x(Length::Fill),
    )
    .height(Length::Fill)
    .style(theme::subtle_scrollable(mode))
    .into()
}

fn view_entry<'a>(app: &'a App, idx: usize, entry: &'a ChatEntry) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    match entry {
        ChatEntry::User {
            text: body,
            attachment_labels,
            image_handles,
        } => {
            let mut bubble_col = column![].spacing(8);

            if !attachment_labels.is_empty() {
                let mut chips = row![].spacing(6);
                for lbl in attachment_labels {
                    chips = chips.push(status_pill(
                        lbl.clone(),
                        t.accent_soft,
                        t.text_secondary,
                        t.border,
                    ));
                }
                bubble_col = bubble_col.push(chips);
            }

            if !image_handles.is_empty() {
                let mut img_row = row![].spacing(8);
                for handle in image_handles {
                    img_row = img_row.push(
                        container(image(handle.clone()).width(Length::Fixed(140.0)))
                            .padding(2)
                            .style(theme::code_box(mode)),
                    );
                }
                bubble_col = bubble_col.push(
                    scrollable(img_row)
                        .direction(scrollable::Direction::Horizontal(
                            scrollable::Scrollbar::new().width(4).scroller_width(4),
                        ))
                        .style(theme::subtle_scrollable(mode)),
                );
            }

            if !body.trim().is_empty() {
                bubble_col = bubble_col.push(text(body.as_str()).size(14.5).color(t.text_primary));
            }

            row![
                space::horizontal(),
                container(bubble_col)
                    .max_width(640.0)
                    .padding([10, 15])
                    .style(theme::bubble_card(mode)),
            ]
            .into()
        }

        ChatEntry::Assistant {
            raw_text,
            markdown: md_content,
            thinking,
            thinking_expanded,
            thinking_started_at,
            thinking_duration_ms,
            ..
        } => {
            let mut col = column![].spacing(10).width(Length::Fill);

            if !thinking.trim().is_empty() {
                let is_streaming_think =
                    app.turn_running && idx + 1 == app.messages.len() && raw_text.is_empty();
                let chev = if *thinking_expanded {
                    icons::CHEVRON_DOWN
                } else {
                    icons::CHEVRON_RIGHT
                };
                let char_count = thinking.chars().count();
                let count_label = if char_count >= 1000 {
                    format!("{:.1}k 字", char_count as f64 / 1000.0)
                } else {
                    format!("{char_count} 字")
                };
                let duration_label = if is_streaming_think {
                    let secs = thinking_started_at
                        .map(|s| s.elapsed().as_secs_f32())
                        .unwrap_or(0.0);
                    format!("正在思考 · {secs:.1}s")
                } else if let Some(ms) = thinking_duration_ms {
                    if *ms >= 1000 {
                        format!("已思考 {:.1} 秒", *ms as f64 / 1000.0)
                    } else {
                        "已思考 <1 秒".to_string()
                    }
                } else {
                    "思考过程".to_string()
                };
                let sparkle_color = if is_streaming_think {
                    t.claude_accent
                } else {
                    t.text_muted
                };

                let mut header_row = row![
                    button(
                        row![
                            icons::icon(chev, 12.0, t.text_muted),
                            icons::icon(icons::SPARKLES, 12.5, sparkle_color),
                            text(duration_label)
                                .size(12.5)
                                .color(if is_streaming_think {
                                    t.text_primary
                                } else {
                                    t.text_secondary
                                }),
                            text(count_label)
                                .size(11)
                                .font(theme::mono_font())
                                .color(t.text_muted),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .padding([4, 8])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ToggleThinkingBlock(idx)),
                    space::horizontal(),
                ]
                .spacing(6)
                .align_y(Alignment::Center);

                if is_streaming_think {
                    header_row = header_row.push(status_pill(
                        "思考中".to_string(),
                        t.claude_accent_soft,
                        t.claude_accent,
                        t.claude_accent,
                    ));
                } else {
                    header_row = header_row.push(
                        button(icons::icon(icons::COPY, 12.0, t.text_muted))
                            .padding([4, 6])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::CopyText(thinking.clone())),
                    );
                }

                let mut think_col = column![header_row].spacing(6);

                if *thinking_expanded {
                    think_col = think_col.push(
                        container(
                            scrollable(text(thinking.as_str()).size(12.5).color(t.text_secondary))
                                .direction(scrollable::Direction::Vertical(
                                    scrollable::Scrollbar::new().width(4).scroller_width(4),
                                ))
                                .style(theme::subtle_scrollable(mode)),
                        )
                        .width(Length::Fill)
                        .max_height(260.0)
                        .padding([10, 12])
                        .style(theme::code_box(mode)),
                    );
                } else if is_streaming_think {
                    // Claude Desktop signature: compact fixed 2-line rolling preview while
                    // streaming thinking — never grows unboundedly or fights the scroll wheel.
                    let tail_lines: Vec<String> = thinking
                        .lines()
                        .rev()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .take(2)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .map(|l| truncate_display_width(l, 72))
                        .collect();
                    if !tail_lines.is_empty() {
                        think_col = think_col.push(
                            container(text(tail_lines.join("\n")).size(12).color(t.text_muted))
                                .width(Length::Fill)
                                .padding([4, 10]),
                        );
                    }
                }

                col = col.push(
                    container(think_col)
                        .width(Length::Fill)
                        .padding([4, 8])
                        .style(theme::quiet_card(mode, 10.0)),
                );
            }

            if !raw_text.is_empty() {
                let md_view = markdown::view(md_content.items(), markdown_settings(mode))
                    .map(|uri| Message::OpenUrl(uri.to_string()));
                col = col.push(md_view);

                col = col.push(
                    row![
                        button(
                            row![
                                icons::icon(icons::COPY, 12.0, t.text_muted),
                                text("复制").size(11).color(t.text_muted),
                            ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        )
                        .padding([3, 8])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::CopyText(raw_text.clone())),
                        space::horizontal(),
                    ]
                    .align_y(Alignment::Center),
                );
            }

            container(col).width(Length::Fill).padding([2, 4]).into()
        }

        ChatEntry::ToolCall {
            name,
            arguments,
            output,
            ok,
            expanded,
            ..
        } => {
            let (badge_label, bg, fg) = match ok {
                None => ("执行中", t.warning_soft, t.warning),
                Some(true) => ("完成", t.success_soft, t.success),
                Some(false) => ("失败", t.error_soft, t.error),
            };
            let chev = if *expanded {
                icons::CHEVRON_DOWN
            } else {
                icons::CHEVRON_RIGHT
            };
            let preview_arg = if arguments.trim().is_empty() {
                String::new()
            } else {
                truncate_chars(arguments, 68)
            };

            let header = button(
                row![
                    icons::icon(chev, 11.5, t.text_muted),
                    status_pill(badge_label.to_string(), bg, fg, fg),
                    text(name.as_str())
                        .size(12.5)
                        .font(theme::mono_font())
                        .color(t.text_primary),
                    text(preview_arg)
                        .size(11.5)
                        .font(theme::mono_font())
                        .color(t.text_muted),
                    space::horizontal(),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .width(Length::Fill),
            )
            .width(Length::Fill)
            .padding([6, 10])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ToggleToolBlock(idx));

            let mut card = column![header].spacing(6).width(Length::Fill);

            if *expanded {
                if !arguments.trim().is_empty() {
                    card = card.push(
                        container(
                            column![
                                text("参数").size(11).color(t.text_muted),
                                text(truncate_multiline(arguments, 2000))
                                    .size(12)
                                    .font(theme::mono_font())
                                    .color(t.text_secondary),
                            ]
                            .spacing(4),
                        )
                        .width(Length::Fill)
                        .padding(10)
                        .style(theme::code_box(mode)),
                    );
                }
                if !output.trim().is_empty() {
                    card = card.push(
                        container(
                            column![
                                row![
                                    text("输出").size(11).color(t.text_muted),
                                    space::horizontal(),
                                    button(icons::icon(icons::COPY, 12.0, t.text_muted))
                                        .padding([2, 5])
                                        .style(theme::ghost_button(mode, false))
                                        .on_press(Message::CopyText(output.clone())),
                                ],
                                text(truncate_multiline(output, 4000))
                                    .size(12)
                                    .font(theme::mono_font())
                                    .color(t.text_secondary),
                            ]
                            .spacing(4),
                        )
                        .width(Length::Fill)
                        .padding(10)
                        .style(theme::code_box(mode)),
                    );
                }
            }

            container(card)
                .width(Length::Fill)
                .padding([3, 4])
                .style(theme::quiet_card(mode, 10.0))
                .into()
        }

        ChatEntry::Notice {
            text: msg,
            is_error,
        } => {
            let (bg, fg, border_c) = if *is_error {
                (t.error_soft, t.error, t.error)
            } else {
                (t.accent_soft, t.text_secondary, t.border)
            };
            container(text(msg.as_str()).size(12.5).color(fg))
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::badge_style(bg, fg, border_c))
                .into()
        }
    }
}

fn view_approval_card<'a>(app: &'a App, approval: &'a PendingApproval) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    container(
        column![
            row![
                status_pill(
                    "需要权限确认".to_string(),
                    t.warning_soft,
                    t.warning,
                    t.warning,
                ),
                text(approval.tool.as_str())
                    .size(13.5)
                    .font(theme::mono_font())
                    .color(t.text_primary),
                space::horizontal(),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            container(
                text(truncate_multiline(&approval.arguments, 1800))
                    .size(12)
                    .font(theme::mono_font())
                    .color(t.text_secondary),
            )
            .width(Length::Fill)
            .padding(10)
            .style(theme::code_box(mode)),
            row![
                button(text("允许执行").size(13))
                    .padding([7, 16])
                    .style(theme::success_button(mode))
                    .on_press(Message::ApproveTool(true)),
                button(text("拒绝").size(13))
                    .padding([7, 16])
                    .style(theme::danger_button(mode))
                    .on_press(Message::ApproveTool(false)),
                space::horizontal(),
            ]
            .spacing(10),
        ]
        .spacing(10),
    )
    .width(Length::Fill)
    .padding(14)
    .style(theme::surface_card(mode, 12.0))
    .into()
}

fn view_question_card<'a>(app: &'a App, state: &'a PendingQuestionState) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut col = column![row![
        status_pill(
            "Agent 需要你的确认".to_string(),
            t.accent_soft,
            t.accent,
            t.border_strong,
        ),
        space::horizontal(),
    ],]
    .spacing(12);

    for (q_idx, q) in state.questions.iter().enumerate() {
        let mut q_col =
            column![text(q.question.as_str()).size(13.5).color(t.text_primary),].spacing(6);

        let selected_set = state.selected.get(&q_idx);
        let mut opts_col = column![].spacing(5);
        for (opt_idx, opt) in q.options.iter().enumerate() {
            let is_selected = selected_set.is_some_and(|set| set.contains(&opt_idx));
            let mark = if is_selected { "●" } else { "○" };
            let mut opt_row = row![
                text(mark)
                    .size(12)
                    .color(if is_selected { t.success } else { t.text_muted }),
                text(opt.label.as_str()).size(12.5).color(t.text_primary),
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            if !opt.description.trim().is_empty() {
                opt_row = opt_row.push(
                    text(format!("— {}", opt.description))
                        .size(11.5)
                        .color(t.text_muted),
                );
            }

            opts_col = opts_col.push(
                button(opt_row)
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(theme::ghost_button(mode, is_selected))
                    .on_press(Message::QuestionToggleOption(q_idx, opt_idx)),
            );
        }

        let custom_val = state
            .custom_text
            .get(&q_idx)
            .map(String::as_str)
            .unwrap_or("");
        q_col = q_col.push(opts_col).push(
            text_input("或输入自定义说明...", custom_val)
                .on_input(move |v| Message::QuestionCustomChanged(q_idx, v))
                .padding([6, 10])
                .size(12.5)
                .style(theme::input_style(mode)),
        );

        col = col.push(q_col);
    }

    col = col.push(
        row![
            button(text("提交回答").size(13))
                .padding([7, 16])
                .style(theme::primary_button(mode))
                .on_press(Message::SubmitQuestion),
            button(text("跳过").size(12.5))
                .padding([7, 12])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::DismissQuestion),
            space::horizontal(),
        ]
        .spacing(8),
    );

    container(col)
        .width(Length::Fill)
        .padding(14)
        .style(theme::surface_card(mode, 12.0))
        .into()
}

fn view_composer(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut wrapper = column![].spacing(8).width(Length::Fill);

    // Optional slash command quick-palette above composer (filtered by typed query)
    if app.slash_palette_open {
        let typed = app.composer.text();
        let slash_query = typed
            .trim()
            .strip_prefix('/')
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let mut pal = column![
            row![
                text("快捷斜杠命令").size(11.5).color(t.text_muted),
                space::horizontal(),
                button(icons::icon(icons::CLOSE_X, 13.0, t.text_muted))
                    .padding([2, 5])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ToggleSlashPalette),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(3);

        let mut matched = 0usize;
        for (cmd, desc) in SLASH_COMMANDS {
            if !slash_query.is_empty()
                && !cmd.to_ascii_lowercase().contains(&slash_query)
                && !desc.to_ascii_lowercase().contains(&slash_query)
            {
                continue;
            }
            matched += 1;
            pal = pal.push(
                button(
                    row![
                        text(*cmd)
                            .size(12)
                            .font(theme::mono_font())
                            .color(t.text_primary)
                            .width(Length::Fixed(92.0)),
                        text(*desc).size(12).color(t.text_muted),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                )
                .width(Length::Fill)
                .padding([5, 8])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::RunSlashCommand((*cmd).to_string())),
            );
        }
        if matched == 0 {
            pal = pal.push(
                container(
                    text("没有匹配的内置斜杠命令，按 Enter 可直接发送给 Agent")
                        .size(11.5)
                        .color(t.text_muted),
                )
                .padding([6, 8]),
            );
        }

        wrapper = wrapper.push(
            container(scrollable(pal).height(Length::Fixed(185.0)))
                .width(Length::Fill)
                .padding(10)
                .style(theme::surface_card(mode, 12.0)),
        );
    }

    let mut card_col = column![].spacing(8).width(Length::Fill);

    // Pending attachments strip
    if !app.pending_attachments.is_empty() {
        let mut att_row = row![].spacing(6).align_y(Alignment::Center);
        for att in &app.pending_attachments {
            att_row = att_row.push(
                container(
                    row![
                        text(att.summary_badge()).size(11.5).color(t.text_secondary),
                        button(icons::icon(icons::CLOSE_X, 11.0, t.text_muted))
                            .padding([1, 3])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::RemoveAttachment(att.id.clone())),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .padding([3, 8])
                .style(theme::badge_style(t.bg_code, t.text_secondary, t.border)),
            );
        }
        card_col = card_col.push(
            scrollable(att_row).direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::new().width(4).scroller_width(4),
            )),
        );
    }

    // Seamless borderless multi-line text editor: Enter / Ctrl+Enter sends, Shift+Enter inserts newline.
    let editor = text_editor(&app.composer)
        .placeholder("描述你想交给 Agent 完成的任务...（Enter 发送，Shift+Enter 换行）")
        .on_action(Message::ComposerAction)
        .key_binding(|key_press: text_editor::KeyPress| {
            if matches!(
                key_press.key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::Enter)
            ) {
                if key_press.modifiers.shift() {
                    return Some(text_editor::Binding::Enter);
                }
                if !key_press.modifiers.alt() {
                    return Some(text_editor::Binding::Custom(Message::SendOrSteer));
                }
            }
            // Prevent raw text paste on Ctrl+Shift+V while global listener pastes clipboard image.
            if key_press.modifiers.command()
                && key_press.modifiers.shift()
                && matches!(key_press.key.as_ref(), keyboard::Key::Character("v"))
            {
                return Some(text_editor::Binding::Sequence(Vec::new()));
            }
            text_editor::Binding::from_key_press(key_press)
        })
        .height(Length::Fixed(78.0))
        .padding([4, 4])
        .size(14.5)
        .style(theme::composer_editor_style(mode));

    card_col = card_col.push(editor);

    // Integrated bottom controls bar (Project · Model · Thinking · Permission · Plan | Attach · Send)
    let current_dir_str = app.snapshot.work_dir.display().to_string();
    let mut extra_dirs: Vec<String> = app
        .sessions
        .iter()
        .take(30)
        .map(|s| s.work_dir.clone())
        .filter(|d| !d.trim().is_empty())
        .collect();
    extra_dirs.insert(0, current_dir_str.clone());
    let project_choices: Vec<ProjectChoice> = app
        .persisted
        .deduped_projects(&extra_dirs)
        .into_iter()
        .map(ProjectChoice::from_path)
        .collect();
    let selected_project = Some(ProjectChoice::from_path(current_dir_str));

    let center_w = center_pane_width(app);
    let compact_composer = center_w < 760.0;

    let project_picker = row![
        icons::icon(icons::FOLDER, 12.5, t.text_muted),
        pick_list(project_choices, selected_project, |choice| {
            Message::SelectProjectWorkDir(choice.path)
        })
        .placeholder("项目")
        .text_size(11.5)
        .padding([3, 5])
        .width(Length::Fixed(if compact_composer { 118.0 } else { 132.0 }))
        .style(theme::ghost_pick_list_style(mode))
        .menu_style(theme::pick_list_menu_style(mode)),
    ]
    .spacing(3)
    .align_y(Alignment::Center);

    // Friendly model selector (preserves distinguishable suffixes like `(Go)` / `(CC)` in menu)
    let mut models: Vec<ModelChoice> = app
        .available_models
        .iter()
        .map(|m| ModelChoice {
            alias: m.alias.clone(),
            label: truncate_display_width(&m.label, 34),
            supports_thinking: m.supports_thinking,
        })
        .collect();
    let selected_model = if app.snapshot.model.is_empty() {
        None
    } else if let Some(found) = models.iter().find(|m| m.alias == app.snapshot.model) {
        Some(found.clone())
    } else {
        let fallback = ModelChoice {
            alias: app.snapshot.model.clone(),
            label: truncate_display_width(&app.snapshot.model, 34),
            supports_thinking: crate::runtime::infer_model_supports_thinking(&app.snapshot.model),
        };
        models.insert(0, fallback.clone());
        Some(fallback)
    };

    let model_picker = row![
        icons::icon(icons::CPU, 12.5, t.text_muted),
        pick_list(models, selected_model, |choice| {
            Message::SwitchModel(choice.alias)
        })
        .placeholder("模型")
        .text_size(11.5)
        .padding([3, 5])
        .width(Length::Fixed(if compact_composer { 172.0 } else { 216.0 }))
        .style(theme::ghost_pick_list_style(mode))
        .menu_style(theme::pick_list_menu_style(mode)),
    ]
    .spacing(3)
    .align_y(Alignment::Center);

    let thinking_choice = ThinkingChoice::from_str(&app.snapshot.thinking);
    let thinking_on = thinking_choice.0 != "off";
    let thinking_picker = row![
        icons::icon(
            icons::SPARKLES,
            12.5,
            if thinking_on {
                t.claude_accent
            } else {
                t.text_muted
            },
        ),
        pick_list(
            ThinkingChoice::ALL.as_slice(),
            Some(thinking_choice),
            |choice| Message::SwitchThinking(choice.0.to_string()),
        )
        .text_size(11.5)
        .padding([3, 5])
        .style(theme::ghost_pick_list_style(mode))
        .menu_style(theme::pick_list_menu_style(mode)),
    ]
    .spacing(3)
    .align_y(Alignment::Center);

    let perm_picker = pick_list(
        PermissionChoice::ALL.as_slice(),
        Some(PermissionChoice(app.snapshot.permission)),
        |choice| Message::SwitchPermission(choice.0),
    )
    .text_size(11.5)
    .padding([3, 5])
    .style(theme::ghost_pick_list_style(mode))
    .menu_style(theme::pick_list_menu_style(mode));

    let plan_chip = button(
        text(if app.snapshot.plan_mode {
            "Plan ●"
        } else {
            "Plan"
        })
        .size(11.5)
        .color(if app.snapshot.plan_mode {
            t.warning
        } else {
            t.text_muted
        }),
    )
    .padding([3, 6])
    .style(theme::ghost_button(mode, app.snapshot.plan_mode))
    .on_press(Message::TogglePlanMode);

    let has_input = !app.composer.text().trim().is_empty() || !app.pending_attachments.is_empty();

    let mut right_actions = row![
        button(icons::icon(icons::PAPERCLIP, 14.0, t.text_muted))
            .padding([6, 6])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::PickAttachments),
        button(icons::icon(icons::IMAGE, 14.0, t.text_muted))
            .padding([6, 6])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::PasteClipboardImage),
        button(
            text("/")
                .size(13)
                .font(theme::mono_font())
                .color(t.text_muted)
        )
        .padding([4, 7])
        .style(theme::ghost_button(mode, app.slash_palette_open))
        .on_press(Message::ToggleSlashPalette),
    ]
    .spacing(4)
    .align_y(Alignment::Center);

    if app.turn_running {
        right_actions = right_actions.push(
            button(
                container(icons::icon(icons::SQUARE_STOP, 12.0, iced::Color::WHITE))
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .width(Length::Fixed(32.0))
            .height(Length::Fixed(32.0))
            .style(theme::stop_circle_button(mode))
            .on_press(Message::CancelTurn),
        );
    }
    right_actions = right_actions.push(
        button(
            container(icons::icon(
                icons::ARROW_UP,
                15.0,
                if has_input {
                    iced::Color::WHITE
                } else {
                    t.text_muted
                },
            ))
            .center_x(Length::Fill)
            .center_y(Length::Fill),
        )
        .width(Length::Fixed(32.0))
        .height(Length::Fixed(32.0))
        .style(theme::send_circle_button(mode, has_input))
        .on_press(Message::SendOrSteer),
    );

    if compact_composer {
        // Split cleanly into 2 rows on narrow panes so Send / Stop NEVER clip off-screen.
        let top_controls = row![project_picker, model_picker, thinking_picker]
            .spacing(4)
            .align_y(Alignment::Center);
        let bottom_controls = row![perm_picker, plan_chip, space::horizontal(), right_actions]
            .spacing(4)
            .align_y(Alignment::Center);
        card_col = card_col.push(top_controls).push(bottom_controls);
    } else {
        let bottom_bar = row![
            project_picker,
            model_picker,
            thinking_picker,
            perm_picker,
            plan_chip,
            space::horizontal(),
            right_actions,
        ]
        .spacing(4)
        .align_y(Alignment::Center);
        card_col = card_col.push(bottom_bar);
    }

    wrapper = wrapper.push(
        container(card_col)
            .width(Length::Fill)
            .padding([12, 14])
            .style(theme::composer_card(mode)),
    );

    // Subtle token & step footer below composer during active chat
    if !app.messages.is_empty()
        && (app.snapshot.total_tokens > 0 || app.snapshot.context_tokens > 0)
    {
        wrapper = wrapper.push(
            row![
                text("Enter 发送 · Shift+Enter 换行 · Ctrl+Shift+V 粘图")
                    .size(11)
                    .color(t.text_muted),
                space::horizontal(),
                text(format!(
                    "ctx {} · total {} · {} 步 / {} 工具",
                    format_tokens(app.snapshot.context_tokens),
                    format_tokens(app.snapshot.total_tokens),
                    app.snapshot.llm_steps,
                    app.snapshot.tool_calls,
                ))
                .size(11)
                .font(theme::mono_font())
                .color(t.text_muted),
            ]
            .padding([0, 6]),
        );
    }

    wrapper.into()
}
