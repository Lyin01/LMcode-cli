//! Sleek matte left sidebar faithful to LMCODE Desktop:
//! brand header, New Chat / Open Project buttons, project picker, search pill,
//! Recent / collapsible Projects session list (supporting 500+ sessions smoothly),
//! and bottom icon-led utility navigation.

use std::collections::HashMap;
use std::path::PathBuf;

use iced::widget::{
    button, column, container, pick_list, row, rule, scrollable, space, text, text_input,
};
use iced::{Alignment, Element, Length, Padding};
use lmcode_core::session::SessionState;

use crate::services::updater::{CURRENT_VERSION, UpdateStatus};
use crate::services::window_state::normalize_project_key;
use crate::state::{App, Message, RightPanel, SessionActivity, SidebarTab};
use crate::theme::{self, ThemeMode};
use crate::views::{
    ProjectChoice, icons, relative_time_label, short_dir_name, status_pill, tab_chip,
    truncate_display_width,
};

const MAX_RECENT_VISIBLE: usize = 80;
const MAX_PER_PROJECT_VISIBLE: usize = 50;

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    // 1. Brand header
    let theme_icon = if mode == ThemeMode::Dark {
        icons::SUN
    } else {
        icons::MOON
    };
    let brand_bar = row![
        icons::icon(icons::LOGO_MARK, 18.0, t.claude_accent),
        text("LMCODE").size(14.5).color(t.text_primary),
        space::horizontal(),
        button(icons::icon(icons::NEW_WINDOW, 14.0, t.text_muted))
            .padding([5, 6])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::OpenNewWindow),
        button(icons::icon(theme_icon, 14.5, t.text_muted))
            .padding([5, 6])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ToggleTheme),
    ]
    .spacing(4)
    .padding([2, 4])
    .align_y(Alignment::Center);

    // 2. Primary action row: [+ 新建对话] [打开项目]
    let action_row = row![
        button(
            row![
                icons::icon(icons::PLUS, 13.5, t.text_primary),
                text("新建对话").size(12.5).color(t.text_primary),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .width(Length::FillPortion(1))
        .padding([7, 10])
        .style(theme::secondary_button(mode))
        .on_press(Message::NewSession),
        button(
            row![
                icons::icon(icons::FOLDER_OPEN, 13.5, t.text_secondary),
                text("打开项目").size(12.5).color(t.text_secondary),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .width(Length::FillPortion(1))
        .padding([7, 10])
        .style(theme::ghost_button(mode, false))
        .on_press(Message::PickProjectDirectory),
    ]
    .spacing(6);

    // 3. Project quick selector (quiet borderless row with folder SVG)
    let current_dir_str = app.snapshot.work_dir.display().to_string();
    let mut extra_dirs: Vec<String> = app
        .sessions
        .iter()
        .take(40)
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
        icons::icon(icons::FOLDER, 13.5, t.text_muted),
        pick_list(project_choices, selected_project, |choice| {
            Message::SelectProjectWorkDir(choice.path)
        })
        .placeholder("选择项目")
        .text_size(12.5)
        .padding([5, 6])
        .width(Length::Fill)
        .style(theme::ghost_pick_list_style(mode))
        .menu_style(theme::pick_list_menu_style(mode)),
    ]
    .spacing(6)
    .padding([0, 4])
    .align_y(Alignment::Center);

    // 4. Clean search pill
    let search_box = container(
        row![
            icons::icon(icons::SEARCH, 13.0, t.text_muted),
            text_input("搜索会话或项目...", &app.sidebar_search)
                .on_input(Message::SidebarSearchChanged)
                .padding([5, 2])
                .size(12.5)
                .style(theme::borderless_input_style(mode))
                .width(Length::Fill),
        ]
        .spacing(7)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([2, 10])
    .style(theme::code_box(mode));

    // 5. Session list header + segmented [最近 | 项目] toggle
    let segmented = container(
        row![
            tab_chip(
                "最近",
                app.sidebar_tab == SidebarTab::Recent,
                mode,
                Message::SetSidebarTab(SidebarTab::Recent),
            ),
            tab_chip(
                "项目",
                app.sidebar_tab == SidebarTab::Projects,
                mode,
                Message::SetSidebarTab(SidebarTab::Projects),
            ),
        ]
        .spacing(2),
    )
    .padding(2)
    .style(theme::segment_container(mode));

    let list_header = row![
        text("会话").size(12).color(t.text_muted),
        space::horizontal(),
        segmented,
    ]
    .padding([2, 4])
    .align_y(Alignment::Center);

    // 6. Filtered sessions list
    let query = app.sidebar_search.trim().to_ascii_lowercase();
    let filtered: Vec<&SessionState> = app
        .sessions
        .iter()
        .filter(|s| {
            if query.is_empty() {
                return true;
            }
            let title = s.title.as_deref().unwrap_or("新对话").to_ascii_lowercase();
            let dir = s.work_dir.to_ascii_lowercase();
            title.contains(&query)
                || dir.contains(&query)
                || s.id.to_ascii_lowercase().contains(&query)
        })
        .collect();

    let mut sessions_col = column![].spacing(2).width(Length::Fill);

    if filtered.is_empty() {
        sessions_col = sessions_col.push(
            container(text("暂无匹配会话").size(12).color(t.text_muted))
                .padding([24, 8])
                .center_x(Length::Fill),
        );
    } else if app.sidebar_tab == SidebarTab::Recent {
        let mut pinned = Vec::new();
        let mut normal = Vec::new();
        for s in filtered {
            if app.persisted.is_pinned(&s.id) {
                pinned.push(s);
            } else {
                normal.push(s);
            }
        }
        if !pinned.is_empty() {
            sessions_col = sessions_col
                .push(container(text("置顶").size(11).color(t.text_muted)).padding([4, 6]));
            for s in pinned {
                sessions_col = sessions_col.push(session_row(app, s, true));
            }
            if !normal.is_empty() {
                sessions_col = sessions_col
                    .push(container(text("最近").size(11).color(t.text_muted)).padding([6, 6]));
            }
        }
        let total_normal = normal.len();
        for s in normal.into_iter().take(MAX_RECENT_VISIBLE) {
            sessions_col = sessions_col.push(session_row(app, s, false));
        }
        if total_normal > MAX_RECENT_VISIBLE {
            sessions_col = sessions_col.push(
                container(
                    text(format!(
                        "还有 {} 条会话，输入关键词即可检索",
                        total_normal - MAX_RECENT_VISIBLE
                    ))
                    .size(11)
                    .color(t.text_muted),
                )
                .padding([8, 6]),
            );
        }
    } else {
        // Group by normalized work_dir key so `E:\repo` and `E:/repo` never split into duplicates.
        let mut group_map: HashMap<String, (String, Vec<&SessionState>)> = HashMap::new();
        let mut group_order: Vec<(String, String)> = Vec::new();
        for s in filtered {
            let (norm_key, display_dir) = if s.work_dir.trim().is_empty() {
                ("未关联项目".to_string(), "未关联项目".to_string())
            } else {
                (normalize_project_key(&s.work_dir), s.work_dir.clone())
            };
            if !group_map.contains_key(&norm_key) {
                group_order.push((norm_key.clone(), s.updated_at.clone()));
            }
            group_map
                .entry(norm_key)
                .or_insert_with(|| (display_dir, Vec::new()))
                .1
                .push(s);
        }
        group_order.sort_by(|a, b| b.1.cmp(&a.1));

        for (norm_key, _) in group_order {
            let Some((work_dir, items)) = group_map.remove(&norm_key) else {
                continue;
            };
            let is_collapsed = query.is_empty() && app.collapsed_projects.contains(&norm_key);
            let chevron = if is_collapsed {
                icons::CHEVRON_RIGHT
            } else {
                icons::CHEVRON_DOWN
            };
            let folder_label = if work_dir == "未关联项目" {
                work_dir.clone()
            } else {
                truncate_display_width(&short_dir_name(&work_dir), 18)
            };

            let group_btn = button(
                row![
                    icons::icon(chevron, 12.0, t.text_muted),
                    icons::icon(icons::FOLDER, 13.0, t.text_muted),
                    text(folder_label).size(12).color(t.text_secondary),
                    space::horizontal(),
                    text(items.len().to_string())
                        .size(11)
                        .font(theme::mono_font())
                        .color(t.text_muted),
                ]
                .spacing(6)
                .align_y(Alignment::Center)
                .width(Length::Fill),
            )
            .width(Length::Fill)
            .padding([5, 6])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ToggleProjectGroup(work_dir.clone()));

            sessions_col = sessions_col.push(group_btn);

            if !is_collapsed {
                let shown_limit = if query.is_empty() {
                    MAX_PER_PROJECT_VISIBLE
                } else {
                    items.len()
                };
                for s in items.iter().take(shown_limit) {
                    let is_pinned = app.persisted.is_pinned(&s.id);
                    sessions_col = sessions_col.push(session_row(app, s, is_pinned));
                }
                if items.len() > shown_limit {
                    sessions_col = sessions_col.push(
                        container(
                            text(format!(
                                "… 其余 {} 条请通过搜索框查找",
                                items.len() - shown_limit
                            ))
                            .size(11)
                            .color(t.text_muted),
                        )
                        .padding([4, 18]),
                    );
                }
            }
        }
    }

    let sessions_scroll = scrollable(container(sessions_col).padding(Padding {
        top: 0.0,
        right: 10.0,
        bottom: 0.0,
        left: 0.0,
    }))
    .direction(scrollable::Direction::Vertical(
        scrollable::Scrollbar::new().width(4).scroller_width(4),
    ))
    .height(Length::Fill)
    .style(theme::subtle_scrollable(mode));

    // 7. Bottom utility navigation with crisp SVG icons
    let has_update = matches!(
        app.update_status,
        UpdateStatus::Available(_) | UpdateStatus::ReadyToInstall { .. }
    );
    let settings_label = if has_update {
        "设置 · 有更新"
    } else {
        "设置"
    };

    let bottom_nav = column![
        nav_item(app, icons::BLOCKS, "技能与 MCP", RightPanel::Extensions),
        nav_item(app, icons::BOOK_OPEN, "记忆库", RightPanel::Memory),
        nav_item(app, icons::FLASK, "LMD Purge", RightPanel::Purge),
        nav_item(app, icons::QR_CODE, "远程连接", RightPanel::Remote),
        nav_item(app, icons::SETTINGS, settings_label, RightPanel::Settings),
        row![
            text(format!("v{CURRENT_VERSION} · Rust"))
                .size(10.5)
                .font(theme::mono_font())
                .color(t.text_muted),
            space::horizontal(),
            text(format!("{} 会话", app.sessions.len()))
                .size(10.5)
                .font(theme::mono_font())
                .color(t.text_muted),
        ]
        .padding([4, 8]),
    ]
    .spacing(2);

    let mut sidebar_content = column![brand_bar, action_row, project_picker, search_box,]
        .spacing(8)
        .padding([10, 10])
        .width(Length::Fill)
        .height(Length::Fill);

    // Claude Desktop style parallel running/waiting/unread tasks quick-switcher
    let parallel_rows = app.parallel_sessions_summary();
    if !parallel_rows.is_empty() {
        let mut active_col = column![
            row![
                text(format!("并行任务 ({})", parallel_rows.len()))
                    .size(11)
                    .color(t.text_muted),
                space::horizontal(),
                button(text("+ 新窗口").size(10.5).color(t.claude_accent))
                    .padding([1, 5])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::OpenNewWindow),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(3);

        for item in parallel_rows.into_iter().take(4) {
            let (badge_txt, bg, fg) = match item.activity {
                SessionActivity::Running => ("运行中", t.claude_accent_soft, t.claude_accent),
                SessionActivity::WaitingApproval => ("待审批", t.warning_soft, t.warning),
                SessionActivity::WaitingQuestion => ("待回复", t.warning_soft, t.warning),
                SessionActivity::CompletedUnread => ("已完成", t.success_soft, t.success),
                SessionActivity::FailedUnread => ("失败", t.error_soft, t.error),
            };
            let title_disp = truncate_display_width(&item.title, 12);
            let mut item_row = row![
                button(
                    row![
                        status_pill(badge_txt.to_string(), bg, fg, fg),
                        text(title_disp)
                            .size(11.5)
                            .wrapping(text::Wrapping::None)
                            .color(if item.is_focused {
                                t.text_primary
                            } else {
                                t.text_secondary
                            }),
                        space::horizontal(),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                )
                .width(Length::Fill)
                .padding([4, 6])
                .style(theme::ghost_button(mode, item.is_focused))
                .on_press(Message::ResumeSession(
                    item.work_dir.clone(),
                    item.session_id.clone(),
                )),
            ]
            .spacing(2)
            .align_y(Alignment::Center);

            if item.activity.is_active() {
                item_row = item_row.push(
                    button(icons::icon(icons::SQUARE_STOP, 10.0, t.error))
                        .padding([4, 5])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::CancelSessionTurn(item.session_id)),
                );
            }
            active_col = active_col.push(item_row);
        }

        sidebar_content = sidebar_content.push(
            container(active_col)
                .width(Length::Fill)
                .padding([6, 8])
                .style(theme::quiet_card(mode, 9.0)),
        );
    }

    sidebar_content = sidebar_content
        .push(list_header)
        .push(sessions_scroll)
        .push(rule::horizontal(1).style(theme::subtle_rule(mode)))
        .push(bottom_nav);

    container(sidebar_content)
        .width(Length::Fixed(258.0))
        .height(Length::Fill)
        .style(theme::sidebar_style(mode))
        .into()
}

fn session_row<'a>(app: &'a App, s: &'a SessionState, pinned: bool) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let active = s.id == app.snapshot.session_id;
    let work_dir = PathBuf::from(&s.work_dir);

    if let Some((_, rename_id, draft)) = &app.renaming_session
        && rename_id == &s.id
    {
        return row![
            text_input("新标题...", draft)
                .on_input(Message::RenameDraftChanged)
                .on_submit(Message::ConfirmRenameSession)
                .size(12)
                .padding([4, 7])
                .style(theme::input_style(mode))
                .width(Length::Fill),
            button(text("保存").size(11))
                .padding([4, 7])
                .style(theme::primary_button(mode))
                .on_press(Message::ConfirmRenameSession),
            button(icons::icon(icons::CLOSE_X, 12.0, t.text_muted))
                .padding([4, 5])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::CancelRenameSession),
        ]
        .spacing(4)
        .align_y(Alignment::Center)
        .into();
    }

    let raw_title = s
        .title
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or("新对话");
    let max_cols = if active { 10 } else { 18 };
    let display_title = truncate_display_width(raw_title, max_cols);
    let ts = relative_time_label(&s.updated_at);

    let activity = app.session_activity(&s.id);
    let icon_color = match activity {
        Some(SessionActivity::Running) => t.claude_accent,
        Some(SessionActivity::WaitingApproval | SessionActivity::WaitingQuestion) => t.warning,
        Some(SessionActivity::CompletedUnread) => t.success,
        Some(SessionActivity::FailedUnread) => t.error,
        None if pinned => t.warning,
        None if active => t.text_primary,
        None => t.text_muted,
    };
    let icon_bytes = if pinned {
        icons::PIN
    } else {
        icons::MESSAGE_SQUARE
    };
    let right_meta: Element<'a, Message> = match activity {
        Some(SessionActivity::Running) => text("●").size(11).color(t.claude_accent).into(),
        Some(SessionActivity::WaitingApproval | SessionActivity::WaitingQuestion) => text("!")
            .size(11.5)
            .font(theme::mono_font())
            .color(t.warning)
            .into(),
        Some(SessionActivity::CompletedUnread) => text("✓").size(11).color(t.success).into(),
        Some(SessionActivity::FailedUnread) => text("!").size(11.5).color(t.error).into(),
        None => text(ts)
            .size(10.5)
            .font(theme::mono_font())
            .wrapping(text::Wrapping::None)
            .color(t.text_muted)
            .into(),
    };

    let main_btn = button(
        row![
            icons::icon(icon_bytes, 12.5, icon_color),
            text(display_title)
                .size(12.5)
                .wrapping(text::Wrapping::None)
                .color(if active {
                    t.text_primary
                } else {
                    t.text_secondary
                }),
            space::horizontal(),
            right_meta,
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([6, 8])
    .style(theme::ghost_button(mode, active))
    .on_press(Message::ResumeSession(work_dir.clone(), s.id.clone()));

    if active {
        row![
            main_btn,
            button(icons::icon(
                icons::PIN,
                12.0,
                if pinned { t.warning } else { t.text_muted },
            ))
            .padding([5, 5])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::TogglePinSession(s.id.clone())),
            button(icons::icon(icons::PENCIL, 12.0, t.text_muted))
                .padding([5, 5])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::StartRenameSession(
                    work_dir.clone(),
                    s.id.clone(),
                    raw_title.to_string(),
                )),
            button(icons::icon(icons::TRASH, 12.0, t.error))
                .padding([5, 5])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::DeleteSession(work_dir, s.id.clone())),
        ]
        .spacing(2)
        .align_y(Alignment::Center)
        .into()
    } else {
        main_btn.into()
    }
}

fn nav_item<'a>(
    app: &'a App,
    icon_bytes: &'static [u8],
    label: &'a str,
    panel: RightPanel,
) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let active = app.active_panel == Some(panel);
    let fg = if active {
        t.text_primary
    } else {
        t.text_secondary
    };
    button(
        row![
            icons::icon(
                icon_bytes,
                14.5,
                if active { t.text_primary } else { t.text_muted }
            ),
            text(label).size(12.5).color(fg),
        ]
        .spacing(9)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([6, 8])
    .style(theme::ghost_button(mode, active))
    .on_press(Message::TogglePanel(panel))
    .into()
}
