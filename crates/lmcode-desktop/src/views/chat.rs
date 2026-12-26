//! Center chat workbench: serene Claude Desktop Welcome screen with starter chips
//! & "欢迎回来" briefing, GPU-rendered streaming markdown with per-block code cards,
//! grouped collapsible tool steps, inline Artifact cards, in-chat search (`Ctrl+F`),
//! message action bars (Copy / Edit & Resend / Regenerate), and auto-growing composer.

use std::path::PathBuf;
use std::sync::Arc;

use iced::widget::{
    button, column, container, image, pick_list, row, rule, scrollable, space, text, text_editor,
    text_input,
};
use iced::{Alignment, Element, Length, Padding, keyboard};

use crate::runtime::ModelChoice;
use crate::services::attachments::AttachmentKind;
use crate::state::{
    App, CHAT_SCROLL_ID, CHAT_SEARCH_INPUT_ID, COMPOSER_ID, ChatEntry, Message, PendingApproval,
    PendingQuestionState, RightPanel, SLASH_COMMANDS, SLASH_PALETTE_SCROLL_ID, SettingsTab,
};
use crate::theme;
use crate::views::{
    PermissionChoice, ProjectChoice, ThinkingChoice, center_pane_width, format_tokens,
    icon_tooltip, icons, relative_time_label, render_markdown, short_dir_name, status_pill,
    truncate_display_width, truncate_multiline,
};

/// Number of newest transcript entries rendered by default. Older entries are
/// kept in memory but not turned into widgets until the user expands history
/// (or searches), so frame cost stays bounded in long-running sessions.
pub const CHAT_RENDER_WINDOW: usize = 300;

/// How many leading transcript entries are folded away for the given flags.
/// Search results and explicitly expanded history render everything.
pub fn hidden_transcript_count(total: usize, searching: bool, expanded: bool) -> usize {
    if searching || expanded || total <= CHAT_RENDER_WINDOW {
        0
    } else {
        total - CHAT_RENDER_WINDOW
    }
}

const STARTER_PROMPTS: &[(&str, &str)] = &[
    (
        "梳理当前项目架构",
        "请分析当前工作区的目录结构、核心模块职责与关键入口文件。",
    ),
    (
        "排查代码 Bug",
        "请帮我检查当前仓库最近的改动，排查潜在逻辑 Bug 与边界条件。",
    ),
    (
        "编写自动化测试",
        "请为核心业务逻辑补充高质量的单元测试与回归测试。",
    ),
    (
        "生成交互原型",
        "请用单个自包含 HTML 文件创建一个简洁精致的交互原型页面。",
    ),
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

    let search_q = if app.chat_search_open {
        app.chat_search_query.trim().to_ascii_lowercase()
    } else {
        String::new()
    };

    let last_assistant_idx = app
        .messages
        .iter()
        .rposition(|e| matches!(e, ChatEntry::Assistant { raw_text, .. } if !raw_text.is_empty()));

    // Long sessions keep thousands of entries in memory. Turning every one of
    // them into widgets on each rebuild is what makes long-running sessions
    // freeze, so only the newest window is rendered; earlier history can be
    // expanded with one click (search still scans and shows every match).
    let hidden_count = hidden_transcript_count(
        app.messages.len(),
        !search_q.is_empty(),
        app.chat_history_expanded,
    );

    let mut transcript = column![].spacing(20).width(Length::Fill);
    if hidden_count > 0 {
        transcript = transcript.push(
            container(
                button(
                    text(format!("展开更早的 {hidden_count} 条消息"))
                        .size(12.5)
                        .color(t.text_secondary),
                )
                .on_press(Message::ExpandChatHistory)
                .padding([8, 14])
                .style(theme::secondary_button(mode)),
            )
            .width(Length::Fill)
            .center_x(Length::Fill),
        );
    }
    let mut matched_count = 0usize;

    let mut i = hidden_count;
    while i < app.messages.len() {
        // Group 2+ consecutive ToolCall entries into a sleek Claude Desktop step-group accordion
        // when not filtering with in-chat search.
        if search_q.is_empty() && matches!(app.messages[i], ChatEntry::ToolCall { .. }) {
            let start = i;
            while i < app.messages.len() && matches!(app.messages[i], ChatEntry::ToolCall { .. }) {
                i += 1;
            }
            if i - start >= 2 {
                transcript = transcript.push(view_tool_group(app, start, i));
                continue;
            }
            transcript = transcript.push(view_entry(app, start, &app.messages[start], false));
            continue;
        }

        let entry = &app.messages[i];
        if !search_q.is_empty() {
            if !entry_matches_query(entry, &search_q) {
                i += 1;
                continue;
            }
            matched_count += 1;
        }
        let is_last_assistant = last_assistant_idx == Some(i);
        transcript = transcript.push(view_entry(app, i, entry, is_last_assistant));
        i += 1;
    }

    if !search_q.is_empty() && matched_count == 0 {
        transcript = transcript.push(
            container(
                text(format!(
                    "未找到包含「{}」的消息",
                    app.chat_search_query.trim()
                ))
                .size(13)
                .color(t.text_muted),
            )
            .width(Length::Fill)
            .padding([24, 16])
            .center_x(Length::Fill),
        );
    }

    // Single calm waiting indicator before first output arrives (or on retry) — never triple badges.
    if app.turn_running {
        let has_live_output = matches!(
            app.messages.last(),
            Some(ChatEntry::Assistant { .. } | ChatEntry::ToolCall { .. })
        );
        if app.retry_banner.is_some() || !has_live_output {
            let banner_text = app.retry_banner.as_deref().unwrap_or("正在思考…");
            let pill_color = if app.retry_banner.is_some() {
                t.warning
            } else {
                t.claude_accent
            };
            let pill_soft = if app.retry_banner.is_some() {
                t.warning_soft
            } else {
                t.claude_accent_soft
            };
            transcript = transcript.push(
                container(
                    row![
                        icons::icon(icons::SPARKLES, 13.0, pill_color),
                        text(banner_text).size(12.5).color(t.text_secondary),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([7, 12])
                .style(theme::badge_style(
                    pill_soft,
                    t.text_secondary,
                    iced::Color {
                        a: 0.22,
                        ..pill_color
                    },
                )),
            );
        }
    }

    if let Some(approval) = &app.pending_approval {
        transcript = transcript.push(view_approval_card(app, approval));
    }

    if let Some(question) = &app.pending_question {
        transcript = transcript.push(view_question_card(app, question));
    }

    let centered_transcript = container(transcript)
        .max_width(780.0)
        .width(Length::Fill)
        .padding([26, 28]);

    let scroll = scrollable(container(centered_transcript).center_x(Length::Fill))
        .id(iced::widget::Id::new(CHAT_SCROLL_ID))
        .on_scroll(Message::ChatScrolled)
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode));

    let mut bottom_stack = column![].spacing(6).width(Length::Fill);

    // Pinned urgent approval/question banner when scrolled up so users never miss a prompt!
    if !app.chat_stick_to_bottom
        && (app.pending_approval.is_some() || app.pending_question.is_some())
    {
        let label = if let Some(ap) = &app.pending_approval {
            format!("待批准工具 `{}` · 点击跳转确认", ap.tool)
        } else {
            "Agent 等待你的回答 · 点击跳转确认".to_string()
        };
        bottom_stack = bottom_stack.push(
            container(
                button(
                    row![
                        text("●").size(9).color(t.warning),
                        text(label).size(12).color(t.warning),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([5, 14])
                .style(theme::secondary_button(mode))
                .on_press(Message::ScrollToBottom),
            )
            .center_x(Length::Fill),
        );
    } else if !app.chat_stick_to_bottom {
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
            container(view_composer(app, false))
                .max_width(780.0)
                .width(Length::Fill),
        )
        .center_x(Length::Fill)
        .padding(Padding {
            top: 4.0,
            right: 28.0,
            bottom: 12.0,
            left: 28.0,
        }),
    );

    let mut root = column![].width(Length::Fill).height(Length::Fill);

    // Optional `Ctrl+F` In-Chat Search bar pinned smoothly above the transcript
    if app.chat_search_open {
        let count_str = if search_q.is_empty() {
            format!("共 {} 条消息", app.messages.len())
        } else {
            format!("匹配 {matched_count} 条")
        };
        let search_bar = container(
            row![
                icons::icon(icons::SEARCH, 14.0, t.text_muted),
                text_input("在当前对话中搜索...", &app.chat_search_query)
                    .id(iced::widget::Id::new(CHAT_SEARCH_INPUT_ID))
                    .on_input(Message::ChatSearchChanged)
                    .size(13)
                    .padding([4, 6])
                    .width(Length::Fill)
                    .style(theme::borderless_input_style(mode)),
                text(count_str)
                    .size(11.5)
                    .font(theme::mono_font())
                    .color(t.text_muted),
                button(icons::icon(icons::CLOSE_X, 13.5, t.text_muted))
                    .padding([3, 5])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::CloseChatSearch),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([6, 18])
        .style(theme::quiet_card(mode, 0.0));
        root = root
            .push(search_bar)
            .push(rule::horizontal(1).style(theme::subtle_rule(mode)));
    }

    root.push(scroll).push(bottom_stack).into()
}

fn entry_matches_query(entry: &ChatEntry, q: &str) -> bool {
    match entry {
        ChatEntry::User {
            text,
            attachment_labels,
            ..
        } => {
            text.to_ascii_lowercase().contains(q)
                || attachment_labels
                    .iter()
                    .any(|l| l.to_ascii_lowercase().contains(q))
        }
        ChatEntry::Assistant {
            raw_text, thinking, ..
        } => raw_text.to_ascii_lowercase().contains(q) || thinking.to_ascii_lowercase().contains(q),
        ChatEntry::ToolCall {
            name,
            arguments,
            output,
            ..
        } => {
            name.to_ascii_lowercase().contains(q)
                || arguments.to_ascii_lowercase().contains(q)
                || output.to_ascii_lowercase().contains(q)
        }
        ChatEntry::Notice { text, .. } => text.to_ascii_lowercase().contains(q),
    }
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

    let greeting_header = row![
        icons::icon(icons::SPARKLES, 26.0, t.claude_accent),
        text(greeting).size(30).color(t.text_primary),
    ]
    .spacing(12)
    .align_y(Alignment::Center);

    let mut content = column![
        container(greeting_header)
            .padding(Padding {
                top: 0.0,
                right: 0.0,
                bottom: 6.0,
                left: 0.0,
            })
            .center_x(Length::Fill),
        view_composer(app, true),
    ]
    .spacing(18)
    .max_width(760.0)
    .width(Length::Fill);

    // Quick-start prompt chips (borderless warm Claude Desktop pills)
    if app.persisted.show_welcome_starters {
        let mut starter_row = row![].spacing(8).align_y(Alignment::Center);
        for (title, prompt) in STARTER_PROMPTS {
            starter_row = starter_row.push(
                button(text(*title).size(12.5))
                    .padding([7, 14])
                    .style(theme::subtle_chip_button(mode))
                    .on_press(Message::ComposerAction(text_editor::Action::Edit(
                        text_editor::Edit::Paste(Arc::new((*prompt).to_string())),
                    ))),
            );
        }
        content = content.push(
            container(
                scrollable(starter_row).direction(scrollable::Direction::Horizontal(
                    scrollable::Scrollbar::new().width(0).scroller_width(0),
                )),
            )
            .center_x(Length::Fill),
        );
    }

    // "欢迎回来" recent sessions briefing card
    if !app.sessions.is_empty() {
        let mut recent_list = column![
            row![
                text("最近对话").size(12.5).color(t.text_secondary),
                space::horizontal(),
                text(format!("共 {} 个会话", app.sessions.len()))
                    .size(11.5)
                    .font(theme::mono_font())
                    .color(t.text_muted),
            ]
            .padding([2, 10])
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
                        icons::icon(icons::MESSAGE_SQUARE, 13.5, t.text_muted),
                        text(truncate_display_width(title, 44))
                            .size(13)
                            .color(t.text_primary),
                        space::horizontal(),
                        text(format!("{dir_short} · {ts}"))
                            .size(11.5)
                            .color(t.text_muted),
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                )
                .width(Length::Fill)
                .padding([8, 10])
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
                .padding([12, 10])
                .style(theme::quiet_card(mode, 14.0)),
        );
    }

    content = content.push(
        container(
            text("Agent 默认仅在所选工作区内操作 · 按 Ctrl+K 速切命令与会话 · 按 Ctrl+, 打开全屏设置")
                .size(11.5)
                .color(t.text_muted),
        )
        .padding([4, 0])
        .center_x(Length::Fill),
    );

    let top_pad = (app.persisted.window_height * 0.13).clamp(52.0, 124.0);
    scrollable(
        container(content)
            .width(Length::Fill)
            .padding(Padding {
                top: top_pad,
                right: 28.0,
                bottom: 48.0,
                left: 28.0,
            })
            .center_x(Length::Fill),
    )
    .height(Length::Fill)
    .style(theme::subtle_scrollable(mode))
    .into()
}

fn view_tool_group<'a>(app: &'a App, start: usize, end: usize) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let slice = &app.messages[start..end];
    let total = slice.len();
    let mut done_ok = 0usize;
    let mut done_err = 0usize;
    let mut running = 0usize;
    for item in slice {
        if let ChatEntry::ToolCall { ok, .. } = item {
            match ok {
                None => running += 1,
                Some(true) => done_ok += 1,
                Some(false) => done_err += 1,
            }
        }
    }
    let is_expanded = app.expanded_tool_groups.contains(&start) || running > 0;
    let chev = if is_expanded {
        icons::CHEVRON_DOWN
    } else {
        icons::CHEVRON_RIGHT
    };

    let (status_label, bg, fg) = if running > 0 {
        (
            format!("执行中 ({}/{total})", done_ok + done_err),
            t.warning_soft,
            t.warning,
        )
    } else if done_err > 0 {
        (format!("{done_err} 项失败"), t.error_soft, t.error)
    } else {
        ("全部完成".to_string(), t.success_soft, t.success)
    };

    let mut preview_names: Vec<&str> = Vec::new();
    for item in slice {
        if let ChatEntry::ToolCall { name, .. } = item
            && !preview_names.contains(&name.as_str())
        {
            preview_names.push(name.as_str());
        }
    }
    let summary_title = format!("执行了 {total} 个工具步骤");
    let hint_cap = if center_pane_width(app) < 600.0 {
        22
    } else {
        44
    };
    let names_hint = truncate_display_width(&preview_names.join(" · "), hint_cap);

    let header = button(
        row![
            icons::icon(chev, 12.0, t.text_muted),
            icons::icon(icons::WRENCH, 12.5, t.text_muted),
            text(summary_title).size(12.5).color(t.text_primary),
            text(names_hint)
                .size(11.5)
                .font(theme::mono_font())
                .color(t.text_muted),
            space::horizontal(),
            status_pill(status_label, bg, fg, fg),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([6, 10])
    .style(theme::ghost_button(mode, false))
    .on_press(Message::ToggleToolGroup(start));

    let mut group_col = column![header].spacing(4).width(Length::Fill);

    if is_expanded {
        let mut inner = column![].spacing(4).width(Length::Fill);
        for offset in 0..total {
            let entry_idx = start + offset;
            if let ChatEntry::ToolCall {
                name,
                arguments,
                summary_preview,
                local_path,
                output,
                ok,
                expanded,
                ..
            } = &app.messages[entry_idx]
            {
                inner = inner.push(view_single_tool_row(
                    app,
                    entry_idx,
                    name,
                    arguments,
                    summary_preview,
                    local_path.as_deref(),
                    output,
                    *ok,
                    *expanded,
                ));
            }
        }
        group_col = group_col.push(container(inner).width(Length::Fill).padding(Padding {
            top: 2.0,
            right: 4.0,
            bottom: 4.0,
            left: 14.0,
        }));
    }

    container(group_col)
        .width(Length::Fill)
        .padding([3, 4])
        .style(theme::quiet_card(mode, 10.0))
        .into()
}

#[allow(clippy::too_many_arguments)]
fn view_single_tool_row<'a>(
    app: &'a App,
    idx: usize,
    name: &'a str,
    arguments: &'a str,
    summary_preview: &'a str,
    local_path: Option<&'a std::path::Path>,
    output: &'a str,
    ok: Option<bool>,
    expanded: bool,
) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let (badge_label, bg, fg) = match ok {
        None => ("执行中", t.warning_soft, t.warning),
        Some(true) => ("完成", t.success_soft, t.success),
        Some(false) => ("失败", t.error_soft, t.error),
    };
    let chev = if expanded {
        icons::CHEVRON_DOWN
    } else {
        icons::CHEVRON_RIGHT
    };
    let arg_cap = if center_pane_width(app) < 600.0 {
        24
    } else {
        48
    };
    let preview_arg = truncate_display_width(summary_preview, arg_cap);
    let tool_local_path = local_path.map(std::path::Path::to_path_buf);

    let toggle_btn = button(
        row![
            icons::icon(chev, 11.5, t.text_muted),
            status_pill(badge_label.to_string(), bg, fg, fg),
            text(name)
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
    .padding([5, 8])
    .style(theme::ghost_button(mode, false))
    .on_press(Message::ToggleToolBlock(idx));

    let header: Element<'a, Message> = if let Some(path) = tool_local_path {
        let open_tip = format!("打开文件：{}", path.display());
        row![
            toggle_btn,
            icon_tooltip(
                button(icons::icon(icons::EXTERNAL_LINK, 12.0, t.link))
                    .padding([5, 6])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::OpenLocalPath(path.clone())),
                open_tip,
                mode,
            ),
            icon_tooltip(
                button(icons::icon(icons::FOLDER_OPEN, 12.0, t.text_muted))
                    .padding([5, 6])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::RevealInExplorer(path)),
                "在资源管理器中定位",
                mode,
            ),
        ]
        .spacing(2)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
    } else {
        toggle_btn.into()
    };

    let mut card = column![header].spacing(6).width(Length::Fill);

    if expanded {
        if !arguments.trim().is_empty() {
            card = card.push(
                container(
                    column![
                        text("参数").size(11).color(t.text_muted),
                        scrollable(
                            text(truncate_multiline(arguments, 2400))
                                .size(12)
                                .font(theme::mono_font())
                                .color(t.text_secondary),
                        )
                        .height(Length::Shrink)
                        .style(theme::subtle_scrollable(mode)),
                    ]
                    .spacing(4),
                )
                .width(Length::Fill)
                .max_height(220.0)
                .padding(10)
                .style(theme::code_box(mode)),
            );
        }
        if !output.trim().is_empty() {
            let copy_key = format!("tool-out-{idx}");
            let copied = app.is_copied(&copy_key);
            card = card.push(
                container(
                    column![
                        row![
                            text("输出").size(11).color(t.text_muted),
                            space::horizontal(),
                            button(
                                row![
                                    icons::icon(
                                        if copied { icons::CHECK } else { icons::COPY },
                                        11.5,
                                        if copied { t.success } else { t.text_muted },
                                    ),
                                    text(if copied { "已复制" } else { "复制" })
                                        .size(11)
                                        .color(if copied { t.success } else { t.text_muted }),
                                ]
                                .spacing(4)
                                .align_y(Alignment::Center),
                            )
                            .padding([2, 6])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::CopyWithKey(copy_key, output.to_string())),
                        ]
                        .align_y(Alignment::Center),
                        scrollable(
                            text(truncate_multiline(output, 4000))
                                .size(12)
                                .font(theme::mono_font())
                                .color(t.text_secondary),
                        )
                        .height(Length::Shrink)
                        .style(theme::subtle_scrollable(mode)),
                    ]
                    .spacing(4),
                )
                .width(Length::Fill)
                .max_height(240.0)
                .padding(10)
                .style(theme::code_box(mode)),
            );
        }
    }

    card.into()
}

fn view_entry<'a>(
    app: &'a App,
    idx: usize,
    entry: &'a ChatEntry,
    is_last_assistant: bool,
) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    match entry {
        ChatEntry::User {
            text: body,
            attachment_labels,
            image_handles,
            ..
        } => {
            // Inline edit & resend mode (Claude Desktop pattern)
            if let Some((edit_idx, draft)) = &app.editing_user_msg
                && *edit_idx == idx
            {
                let edit_card = container(
                    column![
                        text("编辑并重新发送（将撤回此消息之后的回复）")
                            .size(11.5)
                            .color(t.text_muted),
                        text_input("编辑你的问题...", draft)
                            .on_input(Message::EditUserDraftChanged)
                            .on_submit(Message::ConfirmEditResend)
                            .padding([8, 10])
                            .size(13.5)
                            .style(theme::input_style(mode)),
                        row![
                            space::horizontal(),
                            button(text("取消").size(12))
                                .padding([5, 12])
                                .style(theme::ghost_button(mode, false))
                                .on_press(Message::CancelEditResend),
                            button(text("保存并重发").size(12))
                                .padding([5, 14])
                                .style(theme::terracotta_button(mode))
                                .on_press(Message::ConfirmEditResend),
                        ]
                        .spacing(8),
                    ]
                    .spacing(8),
                )
                .max_width(640.0)
                .width(Length::Fill)
                .padding([10, 14])
                .style(theme::surface_card(mode, 14.0));

                return row![space::horizontal(), edit_card].into();
            }

            let mut bubble_col = column![].spacing(8);

            if !attachment_labels.is_empty() {
                let mut chips = row![].spacing(6).align_y(Alignment::Center);
                for lbl in attachment_labels {
                    chips = chips.push(
                        container(
                            row![
                                icons::icon(icons::FILE_TEXT, 11.5, t.text_muted),
                                text(lbl.as_str()).size(11.5).color(t.text_secondary),
                            ]
                            .spacing(5)
                            .align_y(Alignment::Center),
                        )
                        .padding([3, 8])
                        .style(theme::badge_style(
                            t.accent_soft,
                            t.text_secondary,
                            iced::Color {
                                a: 0.22,
                                ..t.border
                            },
                        )),
                    );
                }
                bubble_col = bubble_col.push(
                    scrollable(chips)
                        .direction(scrollable::Direction::Horizontal(
                            scrollable::Scrollbar::new().width(0).scroller_width(0),
                        ))
                        .style(theme::subtle_scrollable(mode)),
                );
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

            let scale = app.persisted.font_scale.clamp(0.85, 1.25);
            if !body.trim().is_empty() {
                bubble_col = bubble_col.push(
                    crate::views::selectable::selectable_text(body.clone(), app.text_clear_seq)
                        .size(15.0 * scale)
                        .color(t.text_primary),
                );
            }

            let copy_key = format!("user-{idx}");
            let copied = app.is_copied(&copy_key);
            let mut action_row = row![
                space::horizontal(),
                button(
                    row![
                        icons::icon(
                            if copied { icons::CHECK } else { icons::COPY },
                            11.5,
                            if copied { t.success } else { t.text_muted },
                        ),
                        text(if copied { "已复制" } else { "复制" })
                            .size(11)
                            .color(if copied { t.success } else { t.text_muted }),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                )
                .padding([2, 6])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::CopyWithKey(copy_key, body.clone())),
            ]
            .spacing(4)
            .align_y(Alignment::Center);

            if !app.turn_running {
                action_row = action_row.push(
                    button(
                        row![
                            icons::icon(icons::PENCIL, 11.0, t.text_muted),
                            text("编辑").size(11).color(t.text_muted),
                        ]
                        .spacing(4)
                        .align_y(Alignment::Center),
                    )
                    .padding([2, 6])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::StartEditUserMsg(idx)),
                );
            }

            column![
                row![
                    space::horizontal(),
                    container(bubble_col)
                        .max_width(620.0)
                        .padding([11, 17])
                        .style(theme::bubble_card(mode)),
                ],
                action_row,
            ]
            .spacing(4)
            .width(Length::Fill)
            .into()
        }

        ChatEntry::Assistant {
            raw_text,
            markdown: md_content,
            referenced_paths,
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
                    let think_key = format!("think-{idx}");
                    let think_copied = app.is_copied(&think_key);
                    header_row = header_row.push(
                        button(icons::icon(
                            if think_copied {
                                icons::CHECK
                            } else {
                                icons::COPY
                            },
                            12.0,
                            if think_copied {
                                t.success
                            } else {
                                t.text_muted
                            },
                        ))
                        .padding([4, 6])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::CopyWithKey(think_key, thinking.clone())),
                    );
                }

                let mut think_col = column![header_row].spacing(6);

                if *thinking_expanded {
                    think_col = think_col.push(
                        container(
                            scrollable(
                                crate::views::selectable::selectable_text(
                                    thinking.clone(),
                                    app.text_clear_seq,
                                )
                                .size(12.5)
                                .color(t.text_secondary),
                            )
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
                col = col.push(render_markdown(app, md_content, format!("msg-{idx}")));

                // Inline clickable Claude Desktop Artifact cards for substantial code/HTML blocks
                let msg_artifacts: Vec<_> = app
                    .chat_artifacts
                    .iter()
                    .filter(|a| a.message_index == idx)
                    .collect();
                for art in msg_artifacts {
                    let is_open = app.active_panel == Some(RightPanel::Artifacts)
                        && app.selected_chat_artifact_id.as_deref() == Some(art.id.as_str());
                    let badge_lbl = if art.is_web_previewable() {
                        format!("{} · 可预览", art.language.to_uppercase())
                    } else {
                        art.language.to_uppercase()
                    };
                    col = col.push(
                        button(
                            row![
                                container(icons::icon(icons::CODE, 14.0, t.claude_accent))
                                    .padding(6)
                                    .style(theme::badge_style(
                                        t.claude_accent_soft,
                                        t.claude_accent,
                                        iced::Color {
                                            a: 0.26,
                                            ..t.claude_accent
                                        },
                                    )),
                                column![
                                    text(art.title.as_str()).size(13).color(t.text_primary),
                                    text(badge_lbl)
                                        .size(11)
                                        .font(theme::mono_font())
                                        .color(t.text_muted),
                                ]
                                .spacing(2)
                                .width(Length::Fill),
                                row![
                                    text(if is_open { "已打开" } else { "打开产物" })
                                        .size(12)
                                        .color(if is_open {
                                            t.claude_accent
                                        } else {
                                            t.text_secondary
                                        }),
                                    icons::icon(
                                        icons::EXTERNAL_LINK,
                                        12.5,
                                        if is_open {
                                            t.claude_accent
                                        } else {
                                            t.text_muted
                                        },
                                    ),
                                ]
                                .spacing(5)
                                .align_y(Alignment::Center),
                            ]
                            .spacing(10)
                            .align_y(Alignment::Center)
                            .width(Length::Fill),
                        )
                        .width(Length::Fill)
                        .padding([10, 14])
                        .style(theme::radio_card_button(mode, is_open))
                        .on_press(Message::OpenChatArtifact(art.id.clone())),
                    );
                }

                // Assistant message action bar (only when not actively streaming this very message)
                let still_streaming_this = app.turn_running && idx + 1 == app.messages.len();
                if !still_streaming_this {
                    // Quick-open & Reveal-in-Explorer chips for local files/folders mentioned in prose
                    if !referenced_paths.is_empty() {
                        let mut file_chips = row![].spacing(6).align_y(Alignment::Center);
                        for rp in referenced_paths {
                            let p = &rp.path;
                            let is_dir = rp.is_dir;
                            let name = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .filter(|s| !s.is_empty())
                                .map(|s| {
                                    if is_dir {
                                        format!("{s}/")
                                    } else {
                                        s.to_string()
                                    }
                                })
                                .unwrap_or_else(|| short_dir_name(&p.to_string_lossy()));
                            let label = truncate_display_width(&name, 26);
                            let icon_bytes = if is_dir {
                                icons::FOLDER
                            } else {
                                icons::FILE_TEXT
                            };
                            let chip_group = container(
                                row![
                                    icon_tooltip(
                                        button(
                                            row![
                                                icons::icon(icon_bytes, 12.0, t.link),
                                                text(label).size(11.5).color(t.text_primary),
                                            ]
                                            .spacing(5)
                                            .align_y(Alignment::Center),
                                        )
                                        .padding([4, 8])
                                        .style(theme::ghost_button(mode, false))
                                        .on_press(Message::OpenLocalPath(p.clone())),
                                        format!("单击打开：{}", p.display()),
                                        mode,
                                    ),
                                    icon_tooltip(
                                        button(icons::icon(icons::FOLDER_OPEN, 12.0, t.text_muted))
                                            .padding([4, 6])
                                            .style(theme::ghost_button(mode, false))
                                            .on_press(Message::RevealInExplorer(p.clone())),
                                        "在资源管理器中定位",
                                        mode,
                                    ),
                                ]
                                .spacing(0)
                                .align_y(Alignment::Center),
                            )
                            .style(theme::quiet_card(mode, 8.0));
                            file_chips = file_chips.push(chip_group);
                        }
                        col = col.push(
                            scrollable(file_chips)
                                .direction(scrollable::Direction::Horizontal(
                                    scrollable::Scrollbar::new().width(4).scroller_width(4),
                                ))
                                .style(theme::subtle_scrollable(mode)),
                        );
                    }

                    let copy_key = format!("asst-{idx}");
                    let copied = app.is_copied(&copy_key);
                    let mut actions = row![
                        button(
                            row![
                                icons::icon(
                                    if copied { icons::CHECK } else { icons::COPY },
                                    12.0,
                                    if copied { t.success } else { t.text_muted },
                                ),
                                text(if copied { "已复制" } else { "复制" })
                                    .size(11.5)
                                    .color(if copied { t.success } else { t.text_muted }),
                            ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        )
                        .padding([3, 8])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::CopyWithKey(copy_key, raw_text.clone())),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center);

                    if is_last_assistant && !app.turn_running {
                        actions = actions.push(
                            button(
                                row![
                                    icons::icon(icons::REFRESH_CW, 11.5, t.text_muted),
                                    text("重新生成").size(11.5).color(t.text_muted),
                                ]
                                .spacing(4)
                                .align_y(Alignment::Center),
                            )
                            .padding([3, 8])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::RegenerateLastTurn),
                        );
                    }
                    col = col.push(actions);
                }
            }

            container(col).width(Length::Fill).padding([2, 4]).into()
        }

        ChatEntry::ToolCall {
            name,
            arguments,
            summary_preview,
            local_path,
            output,
            ok,
            expanded,
            ..
        } => container(view_single_tool_row(
            app,
            idx,
            name,
            arguments,
            summary_preview,
            local_path.as_deref(),
            output,
            *ok,
            *expanded,
        ))
        .width(Length::Fill)
        .padding([3, 4])
        .style(theme::quiet_card(mode, 10.0))
        .into(),

        ChatEntry::Notice {
            text: msg,
            is_error,
            resumable,
        } => {
            let (bg, fg, border_c) = if *is_error {
                (t.error_soft, t.error, iced::Color { a: 0.35, ..t.error })
            } else {
                (t.accent_soft, t.text_secondary, t.border_subtle)
            };

            let mut notice_col = column![text(msg.as_str()).size(12.5).color(fg)].spacing(8);

            if *is_error && !app.turn_running {
                let copy_key = format!("err-{idx}");
                let copied = app.is_copied(&copy_key);
                let lower = msg.to_ascii_lowercase();
                let is_config_err = lower.contains("api key")
                    || lower.contains("401")
                    || lower.contains("403")
                    || lower.contains("credits")
                    || lower.contains("未配置")
                    || lower.contains("balance");

                let mut err_actions = row![].spacing(6).align_y(Alignment::Center);
                if *resumable {
                    err_actions = err_actions
                        .push(
                            button(
                                row![
                                    icons::icon(icons::REFRESH_CW, 11.5, t.claude_accent),
                                    text("继续重试").size(11.5).color(t.claude_accent),
                                ]
                                .spacing(4)
                                .align_y(Alignment::Center),
                            )
                            .padding([4, 10])
                            .style(theme::claude_pill_button(mode, true))
                            .on_press(Message::ResumeInterruptedTurn),
                        )
                        .push(
                            button(
                                row![
                                    icons::icon(icons::ROTATE_CCW, 11.5, t.text_muted),
                                    text("从头重试").size(11.5).color(t.text_muted),
                                ]
                                .spacing(4)
                                .align_y(Alignment::Center),
                            )
                            .padding([4, 9])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::RegenerateLastTurn),
                        );
                } else {
                    err_actions = err_actions.push(
                        button(
                            row![
                                icons::icon(icons::REFRESH_CW, 11.5, t.text_primary),
                                text("重试").size(11.5).color(t.text_primary),
                            ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        )
                        .padding([4, 10])
                        .style(theme::secondary_button(mode))
                        .on_press(Message::RegenerateLastTurn),
                    );
                }

                err_actions = err_actions.push(
                    button(
                        row![
                            icons::icon(
                                if copied { icons::CHECK } else { icons::COPY },
                                11.5,
                                if copied { t.success } else { t.text_muted },
                            ),
                            text(if copied { "已复制" } else { "复制错误" })
                                .size(11.5)
                                .color(if copied { t.success } else { t.text_muted }),
                        ]
                        .spacing(4)
                        .align_y(Alignment::Center),
                    )
                    .padding([4, 9])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::CopyWithKey(copy_key, msg.clone())),
                );

                if is_config_err {
                    err_actions = err_actions.push(
                        button(
                            row![
                                icons::icon(icons::SETTINGS, 11.5, t.claude_accent),
                                text("检查供应商设置").size(11.5).color(t.claude_accent),
                            ]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        )
                        .padding([4, 10])
                        .style(theme::claude_pill_button(mode, true))
                        .on_press(Message::OpenSettingsTab(SettingsTab::Providers)),
                    );
                }

                notice_col = notice_col.push(err_actions);
            } else if *resumable && !app.turn_running {
                let resume_actions = row![
                    button(
                        row![
                            icons::icon(icons::REFRESH_CW, 11.5, t.claude_accent),
                            text("继续执行").size(11.5).color(t.claude_accent),
                        ]
                        .spacing(4)
                        .align_y(Alignment::Center),
                    )
                    .padding([4, 10])
                    .style(theme::claude_pill_button(mode, true))
                    .on_press(Message::ResumeInterruptedTurn),
                    button(
                        row![
                            icons::icon(icons::ROTATE_CCW, 11.5, t.text_muted),
                            text("从头重试").size(11.5).color(t.text_muted),
                        ]
                        .spacing(4)
                        .align_y(Alignment::Center),
                    )
                    .padding([4, 9])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::RegenerateLastTurn),
                ]
                .spacing(6)
                .align_y(Alignment::Center);

                notice_col = notice_col.push(resume_actions);
            }

            container(notice_col)
                .width(Length::Fill)
                .padding([10, 14])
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
                scrollable(
                    text(truncate_multiline(&approval.arguments, 2400))
                        .size(12)
                        .font(theme::mono_font())
                        .color(t.text_secondary),
                )
                .height(Length::Shrink)
                .style(theme::subtle_scrollable(mode)),
            )
            .width(Length::Fill)
            .max_height(220.0)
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
                .style(theme::terracotta_button(mode))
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

fn view_composer(app: &App, show_project_picker: bool) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut wrapper = column![].spacing(8).width(Length::Fill);

    // Optional slash command quick-palette above composer (with keyboard selection highlight)
    if app.slash_palette_open {
        let typed = app.composer.text();
        let slash_query = typed
            .trim()
            .strip_prefix('/')
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let mut pal = column![
            row![
                text("快捷斜杠命令 · ↑↓ 选择 · Enter 执行")
                    .size(11.5)
                    .color(t.text_muted),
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
            let is_sel = matched == app.slash_selected_idx;
            matched += 1;
            pal = pal.push(
                button(
                    row![
                        text(*cmd)
                            .size(12)
                            .font(theme::mono_font())
                            .color(if is_sel {
                                t.claude_accent
                            } else {
                                t.text_primary
                            })
                            .width(Length::Fixed(92.0)),
                        text(*desc).size(12).color(t.text_muted),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                )
                .width(Length::Fill)
                .padding([5, 8])
                .style(theme::ghost_button(mode, is_sel))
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
            container(
                scrollable(pal)
                    .id(iced::widget::Id::new(SLASH_PALETTE_SCROLL_ID))
                    .height(Length::Fixed(185.0))
                    .style(theme::subtle_scrollable(mode)),
            )
            .width(Length::Fill)
            .padding(10)
            .style(theme::surface_card(mode, 12.0)),
        );
    }

    let mut card_col = column![].spacing(8).width(Length::Fill);

    // Pending attachments strip with 44×44 image thumbnails & Lucide document icons
    if !app.pending_attachments.is_empty() {
        let mut att_row = row![].spacing(8).align_y(Alignment::Center);
        for att in &app.pending_attachments {
            let chip: Element<'_, Message> = match &att.kind {
                AttachmentKind::Image { preview_handle, .. } => {
                    let handle = preview_handle.clone();
                    container(
                        row![
                            container(
                                image(handle)
                                    .width(Length::Fixed(42.0))
                                    .height(Length::Fixed(42.0)),
                            )
                            .style(theme::code_box(mode)),
                            column![
                                text(truncate_display_width(&att.name, 16))
                                    .size(11.5)
                                    .color(t.text_primary),
                                text(att.summary_badge()).size(10.5).color(t.text_muted),
                            ]
                            .spacing(1),
                            button(icons::icon(icons::CLOSE_X, 11.5, t.text_muted))
                                .padding([2, 4])
                                .style(theme::ghost_button(mode, false))
                                .on_press(Message::RemoveAttachment(att.id.clone())),
                        ]
                        .spacing(7)
                        .align_y(Alignment::Center),
                    )
                    .padding([4, 8])
                    .style(theme::badge_style(
                        t.bg_code,
                        t.text_secondary,
                        iced::Color {
                            a: 0.28,
                            ..t.border
                        },
                    ))
                    .into()
                }
                _ => container(
                    row![
                        icons::icon(icons::FILE_TEXT, 13.0, t.text_muted),
                        text(att.summary_badge()).size(11.5).color(t.text_secondary),
                        button(icons::icon(icons::CLOSE_X, 11.0, t.text_muted))
                            .padding([1, 3])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::RemoveAttachment(att.id.clone())),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([4, 8])
                .style(theme::badge_style(
                    t.bg_code,
                    t.text_secondary,
                    iced::Color {
                        a: 0.28,
                        ..t.border
                    },
                ))
                .into(),
            };
            att_row = att_row.push(chip);
        }
        card_col = card_col.push(
            scrollable(att_row)
                .direction(scrollable::Direction::Horizontal(
                    scrollable::Scrollbar::new().width(4).scroller_width(4),
                ))
                .style(theme::subtle_scrollable(mode)),
        );
    }

    // Seamless auto-growing multi-line editor:
    // - P0 FIX: ignore key_press when NOT focused so Terminal/Git/Settings inputs keep Enter!
    // - P0 FIX: Ctrl+V smart-pastes images OR text; Ctrl+Shift+V pastes clipboard image directly!
    // - Enter sends (or confirms highlighted slash item), Shift+Enter inserts newline.
    // - Up/Down navigates slash palette when open, or recalls prompt history when empty/browsing.
    let slash_open = app.slash_palette_open;
    let composer_empty = app.composer.is_empty();
    let browsing_history = app.prompt_history_idx.is_some();
    let cursor_line = app.composer.cursor().position.line;
    let line_count = app.composer.line_count().max(1);
    let cursor_on_first_line = cursor_line == 0;
    let cursor_on_last_line = cursor_line + 1 >= line_count;
    let send_with_ctrl_enter = app.persisted.send_with_ctrl_enter;
    let scale = app.persisted.font_scale.clamp(0.85, 1.25);

    let placeholder_text = if app.turn_running {
        if send_with_ctrl_enter {
            "输入追问插入当前轮次…（Ctrl+Enter 发送，Esc 停止）"
        } else {
            "输入追问插入当前轮次…（Enter 发送，Esc 停止）"
        }
    } else if send_with_ctrl_enter {
        "今天想一起完成什么？…（Ctrl+Enter 发送，Enter 换行）"
    } else {
        "今天想一起完成什么？…（Enter 发送，Shift+Enter 换行）"
    };

    let editor = text_editor(&app.composer)
        .id(iced::widget::Id::new(COMPOSER_ID))
        .placeholder(placeholder_text)
        .on_action(Message::ComposerAction)
        .key_binding(move |key_press: text_editor::KeyPress| {
            // CRITICAL P0 GUARD: iced 0.14 invokes key_binding even when Status::Active.
            if !matches!(key_press.status, text_editor::Status::Focused { .. }) {
                return None;
            }
            if matches!(
                key_press.key.as_ref(),
                keyboard::Key::Named(keyboard::key::Named::Enter)
            ) {
                if send_with_ctrl_enter {
                    if key_press.modifiers.command() && !key_press.modifiers.alt() {
                        return Some(text_editor::Binding::Custom(if slash_open {
                            Message::SlashConfirmSelected
                        } else {
                            Message::SendOrSteer
                        }));
                    }
                    if slash_open && !key_press.modifiers.shift() && !key_press.modifiers.alt() {
                        return Some(text_editor::Binding::Custom(Message::SlashConfirmSelected));
                    }
                    return Some(text_editor::Binding::Enter);
                } else {
                    if key_press.modifiers.shift() {
                        return Some(text_editor::Binding::Enter);
                    }
                    if !key_press.modifiers.alt() {
                        return Some(text_editor::Binding::Custom(if slash_open {
                            Message::SlashConfirmSelected
                        } else {
                            Message::SendOrSteer
                        }));
                    }
                }
            }
            // Smart Ctrl+V (image if clipboard holds image, else text).
            // Ctrl+Shift+V is handled once globally in `keys_sub` to avoid double-pasting.
            if key_press.modifiers.command()
                && !key_press.modifiers.shift()
                && !key_press.modifiers.alt()
                && matches!(key_press.key.as_ref(), keyboard::Key::Character("v" | "V"))
            {
                return Some(text_editor::Binding::Custom(Message::ComposerSmartPaste));
            }
            // Slash palette Up/Down navigation
            if slash_open {
                if matches!(
                    key_press.key.as_ref(),
                    keyboard::Key::Named(keyboard::key::Named::ArrowUp)
                ) {
                    return Some(text_editor::Binding::Custom(Message::SlashMoveSelection(
                        -1,
                    )));
                }
                if matches!(
                    key_press.key.as_ref(),
                    keyboard::Key::Named(keyboard::key::Named::ArrowDown)
                ) {
                    return Some(text_editor::Binding::Custom(Message::SlashMoveSelection(1)));
                }
            } else if composer_empty || browsing_history {
                if (composer_empty || cursor_on_first_line)
                    && matches!(
                        key_press.key.as_ref(),
                        keyboard::Key::Named(keyboard::key::Named::ArrowUp)
                    )
                {
                    return Some(text_editor::Binding::Custom(Message::PromptHistoryPrev));
                }
                if browsing_history
                    && cursor_on_last_line
                    && matches!(
                        key_press.key.as_ref(),
                        keyboard::Key::Named(keyboard::key::Named::ArrowDown)
                    )
                {
                    return Some(text_editor::Binding::Custom(Message::PromptHistoryNext));
                }
            }
            text_editor::Binding::from_key_press(key_press)
        })
        .height(Length::Shrink)
        .min_height(50.0)
        .max_height(220.0)
        .padding([4, 4])
        .size(15.0 * scale)
        .style(theme::composer_editor_style(mode));

    card_col = card_col.push(crate::views::selectable::RightClickArea::new(
        editor,
        |point| Message::OpenComposerContextMenu {
            x: point.x,
            y: point.y,
        },
    ));

    // Integrated bottom controls bar
    let center_w = center_pane_width(app);
    let compact_composer = center_w < if show_project_picker { 840.0 } else { 720.0 };

    // Friendly model selector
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
    let model_supports_thinking = selected_model
        .as_ref()
        .map(|m| m.supports_thinking)
        .unwrap_or(true);

    let model_picker = row![
        icons::icon(icons::CPU, 12.5, t.text_muted),
        pick_list(models, selected_model, |choice| {
            Message::SwitchModel(choice.alias)
        })
        .placeholder("模型")
        .text_size(11.5)
        .padding([3, 6])
        .width(Length::Fixed(if compact_composer { 156.0 } else { 196.0 }))
        .style(theme::ghost_pick_list_style(mode))
        .menu_style(theme::pick_list_menu_style(mode)),
    ]
    .spacing(3)
    .align_y(Alignment::Center);

    let thinking_choice = ThinkingChoice::from_str(&app.snapshot.thinking);
    let thinking_on = thinking_choice.0 != "off" && model_supports_thinking;
    let thinking_widget: Element<'_, Message> = if model_supports_thinking {
        let inner = row![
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
        .spacing(2)
        .align_y(Alignment::Center);
        if thinking_on {
            container(inner)
                .padding([0, 4])
                .style(theme::badge_style(
                    t.claude_accent_soft,
                    t.claude_accent,
                    iced::Color {
                        a: 0.26,
                        ..t.claude_accent
                    },
                ))
                .into()
        } else {
            inner.into()
        }
    } else {
        icon_tooltip(
            container(
                row![
                    icons::icon(icons::SPARKLES, 12.0, t.text_muted),
                    text("非思考模型").size(11).color(t.text_muted),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            )
            .padding([3, 6]),
            "当前所选模型未声明推理思考能力",
            mode,
        )
    };

    let active_wire_model = app
        .raw_config
        .models
        .get(&app.snapshot.model)
        .map(|m| m.model.as_str())
        .unwrap_or(app.snapshot.model.as_str());
    let is_deepseek_active = lmcode_llm::providers::is_deepseek_model(active_wire_model)
        || lmcode_llm::providers::is_deepseek_model(&app.snapshot.model);
    let deepseek_opt_chip: Option<Element<'_, Message>> = is_deepseek_active.then(|| {
        icon_tooltip(
            container(text("DS 精简思考").size(10.5).color(t.success))
                .padding([2, 6])
                .style(theme::badge_style(
                    t.success_soft,
                    t.success,
                    iced::Color {
                        a: 0.25,
                        ..t.success
                    },
                )),
            "已检测到 DeepSeek 模型，自动启用防过度思考优化（跨轮清理冗余思考上下文、Flash 思考强度校准、精简推理纪律与多步防循环纠偏）；非 DeepSeek 模型不启用",
            mode,
        )
    });

    let perm_picker = pick_list(
        PermissionChoice::ALL.as_slice(),
        Some(PermissionChoice(app.snapshot.permission)),
        |choice| Message::SwitchPermission(choice.0),
    )
    .text_size(11.5)
    .padding([3, 5])
    .style(theme::ghost_pick_list_style(mode))
    .menu_style(theme::pick_list_menu_style(mode));

    let plan_chip = icon_tooltip(
        button(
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
        .on_press(Message::TogglePlanMode),
        "Plan 只读规划模式 (/plan)",
        mode,
    );

    let has_input = !composer_empty || !app.pending_attachments.is_empty();

    let mut right_actions = row![
        icon_tooltip(
            button(icons::icon(icons::PAPERCLIP, 14.0, t.text_muted))
                .padding([6, 6])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::PickAttachments),
            "附加文件或图片（也支持直接拖入窗口）",
            mode,
        ),
        icon_tooltip(
            button(icons::icon(icons::IMAGE, 14.0, t.text_muted))
                .padding([6, 6])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::PasteClipboardImage),
            "粘贴剪贴板图片 (Ctrl+V / Ctrl+Shift+V)",
            mode,
        ),
        icon_tooltip(
            button(
                text("/")
                    .size(13)
                    .font(theme::mono_font())
                    .color(t.text_muted)
            )
            .padding([4, 7])
            .style(theme::ghost_button(mode, app.slash_palette_open))
            .on_press(Message::ToggleSlashPalette),
            "快捷斜杠命令",
            mode,
        ),
    ]
    .spacing(4)
    .align_y(Alignment::Center);

    if app.turn_running {
        right_actions = right_actions.push(icon_tooltip(
            button(
                container(icons::icon(icons::SQUARE_STOP, 12.5, iced::Color::WHITE))
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .width(Length::Fixed(34.0))
            .height(Length::Fixed(34.0))
            .style(theme::stop_circle_button(mode))
            .on_press(Message::CancelTurn),
            "停止当前生成 (Esc)",
            mode,
        ));
    }
    if !app.turn_running || has_input {
        right_actions = right_actions.push(
            button(
                container(icons::icon(
                    icons::ARROW_UP,
                    15.5,
                    if has_input {
                        iced::Color::WHITE
                    } else {
                        t.text_muted
                    },
                ))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
            )
            .width(Length::Fixed(34.0))
            .height(Length::Fixed(34.0))
            .style(theme::send_circle_button(mode, has_input))
            .on_press(Message::SendOrSteer),
        );
    }

    let mut left_controls = row![].spacing(4).align_y(Alignment::Center);
    if show_project_picker {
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
        let project_picker = row![
            icons::icon(icons::FOLDER, 12.5, t.text_muted),
            pick_list(project_choices, selected_project, |choice| {
                Message::SelectProjectWorkDir(choice.path)
            })
            .placeholder("项目")
            .text_size(11.5)
            .padding([3, 6])
            .width(Length::Fixed(if compact_composer { 104.0 } else { 118.0 }))
            .style(theme::ghost_pick_list_style(mode))
            .menu_style(theme::pick_list_menu_style(mode)),
        ]
        .spacing(3)
        .align_y(Alignment::Center);
        left_controls = left_controls.push(project_picker);
    }

    if compact_composer {
        let top_controls = left_controls.push(model_picker);
        let mut bottom_controls = row![thinking_widget].spacing(4).align_y(Alignment::Center);
        if let Some(ds_chip) = deepseek_opt_chip {
            bottom_controls = bottom_controls.push(ds_chip);
        }
        let bottom_controls = bottom_controls
            .push(perm_picker)
            .push(plan_chip)
            .push(space::horizontal())
            .push(right_actions);
        card_col = card_col.push(top_controls).push(bottom_controls);
    } else {
        let mut bottom_bar = left_controls.push(model_picker).push(thinking_widget);
        if let Some(ds_chip) = deepseek_opt_chip {
            bottom_bar = bottom_bar.push(ds_chip);
        }
        let bottom_bar = bottom_bar
            .push(perm_picker)
            .push(plan_chip)
            .push(space::horizontal())
            .push(right_actions);
        card_col = card_col.push(bottom_bar);
    }

    wrapper = wrapper.push(
        container(card_col)
            .width(Length::Fill)
            .padding([14, 18])
            .style(theme::composer_card(mode)),
    );

    // Subtle token & context budget meter below composer during active chat
    if !app.messages.is_empty()
        && (app.snapshot.total_tokens > 0 || app.snapshot.context_tokens > 0)
    {
        let max_ctx = app.snapshot.max_context_tokens.max(1);
        let pct = ((app.snapshot.context_tokens as f64 / max_ctx as f64) * 100.0).round() as u64;
        let ctx_color = if pct >= 85 {
            t.error
        } else if pct >= 70 {
            t.warning
        } else {
            t.text_muted
        };

        let shortcut_hint = if app.persisted.send_with_ctrl_enter {
            "Ctrl+Enter 发送 · Enter 换行 · Ctrl+K 速切"
        } else {
            "Enter 发送 · Shift+Enter 换行 · Ctrl+K 速切"
        };

        let mut footer = row![].spacing(8).align_y(Alignment::Center);
        if center_w >= 640.0 {
            footer = footer.push(text(shortcut_hint).size(11).color(t.text_muted));
        }
        footer = footer.push(space::horizontal()).push(
            text(format!(
                "ctx {} / {} ({pct}%) · total {} · {} 步",
                format_tokens(app.snapshot.context_tokens),
                format_tokens(max_ctx),
                format_tokens(app.snapshot.total_tokens),
                app.snapshot.llm_steps,
            ))
            .size(11)
            .font(theme::mono_font())
            .color(ctx_color),
        );

        if pct >= 70 && !app.turn_running {
            footer = footer.push(
                button(text("压缩").size(11).color(t.claude_accent))
                    .padding([1, 6])
                    .style(theme::claude_pill_button(mode, true))
                    .on_press(Message::CompactSession),
            );
        }

        wrapper = wrapper.push(container(footer).padding([0, 6]));
    }

    wrapper.into()
}

#[cfg(test)]
mod tests {
    use super::{CHAT_RENDER_WINDOW, hidden_transcript_count};

    #[test]
    fn long_transcripts_fold_beyond_render_window() {
        assert_eq!(hidden_transcript_count(CHAT_RENDER_WINDOW, false, false), 0);
        assert_eq!(
            hidden_transcript_count(CHAT_RENDER_WINDOW + 1, false, false),
            1
        );
        assert_eq!(
            hidden_transcript_count(5_000, false, false),
            5_000 - CHAT_RENDER_WINDOW
        );
        // Search must see all entries; explicit expansion shows everything.
        assert_eq!(hidden_transcript_count(5_000, true, false), 0);
        assert_eq!(hidden_transcript_count(5_000, false, true), 0);
    }
}
