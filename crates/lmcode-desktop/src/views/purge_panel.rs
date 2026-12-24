//! LMD Purge (`lmd-purge 1.7.33`) panel: override prompt block in
//! `~/.lmcode/AGENTS.md`, bundled presets, rule sets, and user skills library.

use iced::widget::{
    button, column, container, row, rule, scrollable, space, text, text_editor, text_input,
};
use iced::{Alignment, Element, Length};

use crate::services::purge::PresetApplyMode;
use crate::state::{App, Message, PurgeTab};
use crate::theme;
use crate::views::{status_pill, tab_chip, truncate_chars};

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let (badge_txt, bg, fg) = if app.purge_status.applied {
        ("已注入 AGENTS.md", t.success_soft, t.success)
    } else {
        ("未应用", t.warning_soft, t.warning)
    };

    let status_bar = container(
        column![
            row![
                status_pill(badge_txt.to_string(), bg, fg, fg),
                text(format!(
                    "{} 规则 · {} 备份",
                    app.purge_status.rules.len(),
                    app.purge_status.backup_count
                ))
                .size(11.5)
                .color(t.text_muted),
                space::horizontal(),
                button(text("AGENTS.md").size(11.5))
                    .padding([4, 7])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::OpenLocalPath(
                        app.purge_status.agents_md_path.clone(),
                    )),
                button(text("目录").size(11.5))
                    .padding([4, 7])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::PurgeRevealDir),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            row![
                button(text("应用清洗到 AGENTS.md").size(12.5))
                    .padding([6, 12])
                    .style(theme::terracotta_button(mode))
                    .on_press(Message::PurgeApply),
                button(text("还原覆盖段").size(12.5))
                    .padding([6, 12])
                    .style(theme::danger_button(mode))
                    .on_press(Message::PurgeRevert),
                button(text("刷新").size(12))
                    .padding([6, 10])
                    .style(theme::secondary_button(mode))
                    .on_press(Message::RefreshPurge {
                        reload_editor: true,
                    }),
            ]
            .spacing(8),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(10)
    .style(theme::surface_card(mode, 8.0));

    let tabs = row![
        tab_chip(
            "覆盖段",
            app.purge_tab == PurgeTab::Override,
            mode,
            Message::SetPurgeTab(PurgeTab::Override),
        ),
        tab_chip(
            "预设模板",
            app.purge_tab == PurgeTab::Presets,
            mode,
            Message::SetPurgeTab(PurgeTab::Presets),
        ),
        tab_chip(
            "规则库",
            app.purge_tab == PurgeTab::Rules,
            mode,
            Message::SetPurgeTab(PurgeTab::Rules),
        ),
        tab_chip(
            "技能包",
            app.purge_tab == PurgeTab::Skills,
            mode,
            Message::SetPurgeTab(PurgeTab::Skills),
        ),
    ]
    .spacing(6);

    let body = match app.purge_tab {
        PurgeTab::Override => view_override(app),
        PurgeTab::Presets => view_presets(app),
        PurgeTab::Rules => view_rules(app),
        PurgeTab::Skills => view_skills(app),
    };

    column![
        status_bar,
        tabs,
        rule::horizontal(1).style(theme::subtle_rule(mode)),
        body
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn view_override(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let bundled_note = match &app.purge_status.bundled_plugin_dir {
        Some(dir) => format!("内置插件源: {}", dir.display()),
        None => "内置插件源: 未找到 plugins/lmd-purge".to_string(),
    };

    column![
        text(format!(
            "目标文件: {}",
            app.purge_status.agents_md_path.display()
        ))
        .size(11.5)
        .font(theme::mono_font())
        .color(t.text_muted),
        text(bundled_note)
            .size(11)
            .font(theme::mono_font())
            .color(t.text_muted),
        text_editor(&app.purge_prompt_editor)
            .placeholder("在此编写会话覆盖提示词（保存后点击上方「应用清洗」写入 AGENTS.md）...")
            .on_action(Message::PurgePromptAction)
            .height(Length::Fill)
            .padding(10)
            .size(13)
            .style(theme::editor_style(mode)),
        row![
            button(text("保存正文").size(12.5))
                .padding([6, 14])
                .style(theme::terracotta_button(mode))
                .on_press(Message::PurgeSavePrompt),
            button(
                text(if app.is_confirm_armed("purge-clear-prompt") {
                    "确认清空?"
                } else {
                    "清空"
                })
                .size(12.5),
            )
            .padding([6, 12])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ArmPurgeClearPrompt),
            space::horizontal(),
        ]
        .spacing(8),
    ]
    .spacing(8)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn view_presets(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.purge_presets.is_empty() {
        list = list.push(
            text("未发现内置预设模板目录（plugins/lmd-purge/presets）。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        for preset in &app.purge_presets {
            list = list.push(
                container(
                    column![
                        row![
                            text(preset.label.as_str()).size(13.5).color(t.text_primary),
                            space::horizontal(),
                            status_pill(
                                preset.category.clone(),
                                t.accent_soft,
                                t.text_secondary,
                                t.border,
                            ),
                        ]
                        .align_y(Alignment::Center),
                        text(preset.description.as_str())
                            .size(12)
                            .color(t.text_muted),
                        text(truncate_chars(&preset.body, 140))
                            .size(11.5)
                            .font(theme::mono_font())
                            .color(t.text_secondary),
                        row![
                            button(text("替换覆盖段").size(11.5))
                                .padding([4, 10])
                                .style(theme::terracotta_button(mode))
                                .on_press(Message::PurgeUsePreset(
                                    preset.id.clone(),
                                    PresetApplyMode::Replace,
                                )),
                            button(text("追加").size(11.5))
                                .padding([4, 10])
                                .style(theme::secondary_button(mode))
                                .on_press(Message::PurgeUsePreset(
                                    preset.id.clone(),
                                    PresetApplyMode::Append,
                                )),
                            button(text("存为规则").size(11.5))
                                .padding([4, 10])
                                .style(theme::ghost_button(mode, false))
                                .on_press(Message::PurgeUsePreset(
                                    preset.id.clone(),
                                    PresetApplyMode::SaveAsRule,
                                )),
                        ]
                        .spacing(6),
                    ]
                    .spacing(6),
                )
                .width(Length::Fill)
                .padding(10)
                .style(theme::surface_card(mode, 8.0)),
            );
        }
    }

    scrollable(list)
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode))
        .into()
}

fn view_rules(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let add_form = container(
        column![
            text("新增 / 更新规则").size(12.5).color(t.text_secondary),
            text_input("规则 ID（如 concise-reply）", &app.purge_new_rule_id)
                .on_input(Message::PurgeNewRuleIdChanged)
                .padding([6, 10])
                .size(12.5)
                .style(theme::input_style(mode)),
            text_input("规则内容（Markdown 正文）...", &app.purge_new_rule_body)
                .on_input(Message::PurgeNewRuleBodyChanged)
                .on_submit(Message::PurgeSaveRule)
                .padding([6, 10])
                .size(12.5)
                .style(theme::input_style(mode)),
            button(text("保存规则").size(12))
                .padding([5, 12])
                .style(theme::terracotta_button(mode))
                .on_press(Message::PurgeSaveRule),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(10)
    .style(theme::surface_card(mode, 8.0));

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.purge_status.rules.is_empty() {
        list = list.push(text("暂无规则。").size(12.5).color(t.text_muted));
    } else {
        for r in &app.purge_status.rules {
            let (st_txt, bg, fg) = if r.enabled {
                ("启用", t.success_soft, t.success)
            } else {
                ("停用", t.accent_soft, t.text_muted)
            };
            list = list.push(
                container(
                    column![
                        row![
                            text(r.id.as_str())
                                .size(13)
                                .font(theme::mono_font())
                                .color(t.text_primary),
                            status_pill(st_txt.to_string(), bg, fg, fg),
                            space::horizontal(),
                            button(text(if r.enabled { "停用" } else { "启用" }).size(11.5))
                                .padding([3, 8])
                                .style(theme::secondary_button(mode))
                                .on_press(Message::PurgeToggleRule(r.id.clone(), !r.enabled)),
                            button(
                                text(if app.is_confirm_armed(&format!("purge-rule:{}", r.id)) {
                                    "确认删除?"
                                } else {
                                    "删除"
                                })
                                .size(11.5),
                            )
                            .padding([3, 8])
                            .style(theme::danger_button(mode))
                            .on_press(Message::ArmPurgeDeleteRule(r.id.clone())),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                        text(truncate_chars(&r.body, 180))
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

    column![
        add_form,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn view_skills(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let actions = row![
        button(text("同步内置技能包").size(12))
            .padding([6, 12])
            .style(theme::terracotta_button(mode))
            .on_press(Message::PurgeSyncSkills),
        button(text("导入本地技能目录...").size(12))
            .padding([6, 12])
            .style(theme::secondary_button(mode))
            .on_press(Message::PurgeImportSkillDialog),
    ]
    .spacing(8);

    let mut list = column![].spacing(8).width(Length::Fill);
    if app.purge_skills.is_empty() {
        list = list.push(
            text("~/.agents/skills 下暂无已安装技能。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        for sk in &app.purge_skills {
            list = list.push(
                container(
                    column![
                        row![
                            text(sk.name.as_str()).size(13).color(t.text_primary),
                            space::horizontal(),
                            button(
                                text(if app.is_confirm_armed(&format!("purge-skill:{}", sk.id)) {
                                    "确认删除?"
                                } else {
                                    "删除"
                                })
                                .size(11.5),
                            )
                            .padding([3, 8])
                            .style(theme::danger_button(mode))
                            .on_press(Message::ArmPurgeDeleteSkill(sk.id.clone())),
                        ]
                        .align_y(Alignment::Center),
                        text(truncate_chars(&sk.description, 160))
                            .size(12)
                            .color(t.text_muted),
                        text(sk.path.display().to_string())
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
    }

    column![
        actions,
        scrollable(list)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
