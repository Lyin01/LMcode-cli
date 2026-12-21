//! Git Review & Worktrees right-drawer panel.

use std::path::PathBuf;

use iced::widget::{button, column, container, row, rule, scrollable, space, text, text_input};
use iced::{Alignment, Element, Length};

use crate::services::git::{DiffHunk, DiffSectionKind, GitChangeKind, HunkAction};
use crate::services::window_state::normalize_project_key;
use crate::state::{App, GitTab, Message, git_hunk_confirm_key};
use crate::theme;
use crate::views::{icon_tooltip, status_pill, tab_chip, truncate_chars, truncate_display_width};

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;

    let tabs = row![
        tab_chip(
            "变更审查",
            app.git_tab == GitTab::Changes,
            mode,
            Message::SetGitTab(GitTab::Changes),
        ),
        tab_chip(
            "Worktrees",
            app.git_tab == GitTab::Worktrees,
            mode,
            Message::SetGitTab(GitTab::Worktrees),
        ),
        space::horizontal(),
        button(text("刷新").size(12))
            .padding([4, 10])
            .style(theme::secondary_button(mode))
            .on_press(if app.git_tab == GitTab::Changes {
                Message::RefreshGit
            } else {
                Message::RefreshWorktrees
            }),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let body = match app.git_tab {
        GitTab::Changes => view_changes(app),
        GitTab::Worktrees => view_worktrees(app),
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

fn view_changes(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    if !app.git_repo.is_repo {
        let err = app
            .git_repo
            .error
            .as_deref()
            .unwrap_or("当前工作目录不是 Git 仓库。");
        return container(text(err).size(13).color(t.text_muted))
            .padding(20)
            .center_x(Length::Fill)
            .into();
    }

    let branch_label = app
        .git_repo
        .branch
        .as_deref()
        .unwrap_or(if app.git_repo.detached {
            "HEAD (detached)"
        } else {
            "unknown"
        });

    let header = row![
        status_pill(
            truncate_display_width(branch_label, 18),
            t.accent_soft,
            t.text_primary,
            t.border_strong,
        ),
        text(format!("↑{} ↓{}", app.git_repo.ahead, app.git_repo.behind))
            .size(11.5)
            .font(theme::mono_font())
            .color(t.text_muted),
        space::horizontal(),
        button(text("全部暂存").size(11.5))
            .padding([4, 8])
            .style(theme::secondary_button(mode))
            .on_press(Message::GitStageAll(true)),
        button(text("全部取消").size(11.5))
            .padding([4, 8])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::GitStageAll(false)),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    // Commit bar
    let commit_row = row![
        text_input("输入提交说明 (Commit message)...", &app.commit_message)
            .on_input(Message::GitCommitMsgChanged)
            .on_submit(Message::GitCommit)
            .padding([6, 10])
            .size(12.5)
            .style(theme::input_style(mode))
            .width(Length::Fill),
        button(text("提交").size(12.5))
            .padding([6, 14])
            .style(theme::terracotta_button(mode))
            .on_press(Message::GitCommit),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    // Changed files list
    let mut files_col = column![].spacing(4).width(Length::Fill);
    if app.git_repo.changes.is_empty() {
        files_col = files_col.push(
            container(
                text("工作区干净，暂无未提交改动。")
                    .size(12.5)
                    .color(t.text_muted),
            )
            .padding([12, 6]),
        );
    } else {
        for change in &app.git_repo.changes {
            let is_untracked = change.kind == GitChangeKind::Untracked;
            let selected = app
                .selected_git_file
                .as_ref()
                .is_some_and(|(p, _)| p == &change.path);
            let kind_color = match change.kind {
                GitChangeKind::Added | GitChangeKind::Untracked => t.success,
                GitChangeKind::Deleted => t.error,
                _ => t.warning,
            };

            let display_path = match &change.original_path {
                Some(orig) => format!("{orig} → {}", change.path),
                None => change.path.clone(),
            };
            let mut file_row = row![
                text(change.kind.short_label())
                    .size(11.5)
                    .font(theme::mono_font())
                    .color(kind_color)
                    .width(Length::Fixed(16.0)),
                button(
                    text(truncate_chars(&display_path, 38))
                        .size(12)
                        .font(theme::mono_font())
                        .color(if selected {
                            t.text_primary
                        } else {
                            t.text_secondary
                        }),
                )
                .width(Length::Fill)
                .padding([4, 6])
                .style(theme::ghost_button(mode, selected))
                .on_press(Message::SelectGitFile(change.path.clone(), is_untracked)),
            ]
            .spacing(4)
            .align_y(Alignment::Center);

            if change.unstaged || is_untracked {
                file_row = file_row.push(icon_tooltip(
                    button(text("+").size(12).color(t.success))
                        .padding([2, 7])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::GitStageFile(change.path.clone(), true)),
                    "暂存此文件",
                    mode,
                ));
            }
            if change.staged {
                file_row = file_row.push(icon_tooltip(
                    button(text("−").size(12).color(t.warning))
                        .padding([2, 7])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::GitStageFile(change.path.clone(), false)),
                    "取消暂存此文件",
                    mode,
                ));
            }
            let discard_armed = app.is_confirm_armed(&format!("git-discard:{}", change.path));
            let discard_btn = if discard_armed {
                button(text("确认?").size(11).color(t.error))
                    .padding([2, 6])
                    .style(theme::danger_button(mode))
                    .on_press(Message::ArmGitDiscardFile(
                        change.path.clone(),
                        is_untracked,
                    ))
            } else {
                button(text("丢弃").size(11).color(t.error))
                    .padding([2, 6])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ArmGitDiscardFile(
                        change.path.clone(),
                        is_untracked,
                    ))
            };
            file_row = file_row.push(discard_btn);

            files_col = files_col.push(file_row);
        }
    }

    let files_box = container(
        scrollable(files_col)
            .height(Length::Fixed(190.0))
            .style(theme::subtle_scrollable(mode)),
    )
    .width(Length::Fill)
    .padding(6)
    .style(theme::code_box(mode));

    // Diff viewer
    let diff_area: Element<'_, Message> = if let Some(diff) = &app.git_diff {
        let mut diff_col = column![
            row![
                text(truncate_display_width(&diff.path, 34))
                    .size(12.5)
                    .font(theme::mono_font())
                    .color(t.text_primary),
                space::horizontal(),
                if diff.is_binary {
                    status_pill("二进制".to_string(), t.warning_soft, t.warning, t.warning)
                } else if diff.is_untracked {
                    status_pill("未跟踪".to_string(), t.success_soft, t.success, t.success)
                } else {
                    status_pill(
                        format!(
                            "已暂存 {} 块 · 未暂存 {} 块",
                            diff.staged_hunks.len(),
                            diff.unstaged_hunks.len()
                        ),
                        t.accent_soft,
                        t.text_secondary,
                        t.border,
                    )
                },
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(10)
        .width(Length::Fill);

        if diff.is_binary {
            diff_col = diff_col.push(
                text("二进制文件无法展示文本 diff。")
                    .size(12)
                    .color(t.text_muted),
            );
        } else if diff.is_untracked {
            diff_col = diff_col.push(
                container(
                    scrollable(
                        text(diff.raw_preview.as_str())
                            .size(11.5)
                            .font(theme::mono_font())
                            .wrapping(text::Wrapping::None)
                            .color(t.text_secondary),
                    )
                    .direction(scrollable::Direction::Horizontal(
                        scrollable::Scrollbar::new().width(4).scroller_width(4),
                    ))
                    .style(theme::subtle_scrollable(mode)),
                )
                .width(Length::Fill)
                .padding(8)
                .style(theme::code_box(mode)),
            );
        } else {
            if !diff.staged_hunks.is_empty() {
                diff_col = diff_col.push(text("已暂存变更 (Staged)").size(12).color(t.success));
                for hunk in &diff.staged_hunks {
                    diff_col = diff_col.push(view_hunk(app, DiffSectionKind::Staged, hunk));
                }
            }
            if !diff.unstaged_hunks.is_empty() {
                diff_col = diff_col.push(text("未暂存变更 (Unstaged)").size(12).color(t.warning));
                for hunk in &diff.unstaged_hunks {
                    diff_col = diff_col.push(view_hunk(app, DiffSectionKind::Unstaged, hunk));
                }
            }
            if diff.staged_hunks.is_empty() && diff.unstaged_hunks.is_empty() {
                diff_col =
                    diff_col.push(text("该文件当前无文本 diff。").size(12).color(t.text_muted));
            }
        }

        scrollable(diff_col)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode))
            .into()
    } else {
        container(
            text("点击上方文件即可查看逐块 Diff，并支持按 Hunk 暂存 / 撤回 / 丢弃。")
                .size(12)
                .color(t.text_muted),
        )
        .padding(16)
        .center_x(Length::Fill)
        .into()
    };

    column![header, commit_row, files_box, diff_area]
        .spacing(10)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn view_hunk<'a>(
    app: &'a App,
    section: DiffSectionKind,
    hunk: &'a DiffHunk,
) -> Element<'a, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut action_row = row![
        text(truncate_chars(&hunk.header, 42))
            .size(11)
            .font(theme::mono_font())
            .color(t.link),
        space::horizontal(),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    match section {
        DiffSectionKind::Staged => {
            action_row = action_row.push(
                button(text("撤回块").size(11))
                    .padding([2, 7])
                    .style(theme::secondary_button(mode))
                    .on_press(Message::GitHunkAction(
                        section,
                        hunk.patch.clone(),
                        HunkAction::Unstage,
                    )),
            );
        }
        DiffSectionKind::Unstaged => {
            let hunk_armed = app.is_confirm_armed(&git_hunk_confirm_key(&hunk.patch));
            action_row = action_row
                .push(
                    button(text("暂存块").size(11))
                        .padding([2, 7])
                        .style(theme::success_button(mode))
                        .on_press(Message::GitHunkAction(
                            section,
                            hunk.patch.clone(),
                            HunkAction::Stage,
                        )),
                )
                .push(
                    button(
                        text(if hunk_armed {
                            "确认丢弃?"
                        } else {
                            "丢弃块"
                        })
                        .size(11),
                    )
                    .padding([2, 7])
                    .style(theme::danger_button(mode))
                    .on_press(Message::ArmGitHunkDiscard(section, hunk.patch.clone())),
                );
        }
    }

    let mut lines_col = column![].spacing(1);
    for line in &hunk.lines {
        let color = if line.starts_with('+') && !line.starts_with("+++") {
            t.success
        } else if line.starts_with('-') && !line.starts_with("---") {
            t.error
        } else if line.starts_with("@@") {
            t.link
        } else {
            t.text_secondary
        };
        lines_col = lines_col.push(
            text(line.as_str())
                .size(11.5)
                .font(theme::mono_font())
                .wrapping(text::Wrapping::None)
                .color(color),
        );
    }

    let lines_scroll = scrollable(lines_col)
        .direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::new().width(4).scroller_width(4),
        ))
        .style(theme::subtle_scrollable(mode));

    container(column![action_row, lines_scroll].spacing(6))
        .width(Length::Fill)
        .padding(8)
        .style(theme::code_box(mode))
        .into()
}

fn view_worktrees(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let create_row = row![
        text_input(
            "新 Worktree 分支名（如 feat/ui-polish）...",
            &app.new_worktree_branch
        )
        .on_input(Message::WorktreeBranchChanged)
        .on_submit(Message::AddWorktree)
        .padding([6, 10])
        .size(12.5)
        .style(theme::input_style(mode))
        .width(Length::Fill),
        button(text("创建 Worktree").size(12))
            .padding([6, 12])
            .style(theme::terracotta_button(mode))
            .on_press(Message::AddWorktree),
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.worktrees.is_empty() {
        list = list.push(
            text("暂无 Git Worktree 列表。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        let current_root = app
            .git_repo
            .root
            .as_deref()
            .unwrap_or(&app.snapshot.work_dir);
        let current_key = normalize_project_key(&current_root.to_string_lossy());
        for (wt_idx, wt) in app.worktrees.iter().enumerate() {
            let branch = wt.branch.clone().unwrap_or_else(|| "detached".to_string());
            let is_current = normalize_project_key(&wt.path) == current_key;
            let is_main_repo = wt_idx == 0;

            let mut actions = row![
                button(text("分叉并切换会话").size(11.5))
                    .padding([4, 9])
                    .style(theme::secondary_button(mode))
                    .on_press(Message::HandoffToWorktree(
                        PathBuf::from(&wt.path),
                        branch.clone()
                    )),
                button(text("打开目录").size(11.5))
                    .padding([4, 9])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::RevealInExplorer(PathBuf::from(&wt.path))),
                space::horizontal(),
            ]
            .spacing(6);

            if !is_current && !is_main_repo {
                let wt_armed = app.is_confirm_armed(&format!("rm-wt:{}", wt.path));
                actions = actions.push(
                    button(text(if wt_armed { "确认移除?" } else { "移除" }).size(11.5))
                        .padding([4, 9])
                        .style(theme::danger_button(mode))
                        .on_press(Message::ArmRemoveWorktree(wt.path.clone())),
                );
            }

            let card = container(
                column![
                    row![
                        status_pill(
                            branch,
                            if is_current {
                                t.success_soft
                            } else {
                                t.accent_soft
                            },
                            if is_current {
                                t.success
                            } else {
                                t.text_primary
                            },
                            if is_current { t.success } else { t.border },
                        ),
                        text(truncate_chars(&wt.head, 10))
                            .size(11)
                            .font(theme::mono_font())
                            .color(t.text_muted),
                        space::horizontal(),
                        if is_current {
                            text("当前").size(11).color(t.success)
                        } else if is_main_repo {
                            text("主仓库").size(11).color(t.text_muted)
                        } else {
                            text("").size(11)
                        },
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    text(wt.path.as_str())
                        .size(11.5)
                        .font(theme::mono_font())
                        .color(t.text_secondary),
                    actions,
                ]
                .spacing(8),
            )
            .width(Length::Fill)
            .padding(10)
            .style(theme::surface_card(mode, 8.0));

            list = list.push(card);
        }
    }

    column![
        create_row,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
