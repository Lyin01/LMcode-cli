//! Settings panel with 6 sub-tabs: Providers (+ live balance/quota), Models,
//! Safety & Sandbox, Loop Control, Raw `config.toml`, and About & Auto-Updater.

use iced::widget::{
    button, column, container, pick_list, row, rule, scrollable, space, text, text_editor,
    text_input,
};
use iced::{Alignment, Element, Length};
use lmcode_core::config::{FileSandboxMode, PermissionMode, default_config_path};

use crate::services::updater::{CURRENT_VERSION, UpdateStatus};
use crate::state::{App, Message, SettingsTab};
use crate::theme;
use crate::views::{status_pill, tab_chip, truncate_display_width};

const PROVIDER_TYPES: &[&str] = &[
    "openai",
    "anthropic",
    "google-genai",
    "openai_responses",
    "vertexai",
    "lmcode",
];

/// UTF-8 safe API key masking (never slices on byte boundaries, so non-ASCII keys never panic).
pub(crate) fn mask_api_key(api_key: Option<&str>) -> String {
    match api_key.map(str::trim) {
        Some(k) if k.chars().count() > 8 => {
            let head: String = k.chars().take(4).collect();
            let tail: String = k
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{head}••••{tail}")
        }
        Some(k) if !k.is_empty() => "••••••".to_string(),
        _ => "未设置".to_string(),
    }
}

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;

    let tabs = row![
        tab_chip(
            "供应商",
            app.settings_tab == SettingsTab::Providers,
            mode,
            Message::SetSettingsTab(SettingsTab::Providers),
        ),
        tab_chip(
            "模型",
            app.settings_tab == SettingsTab::Models,
            mode,
            Message::SetSettingsTab(SettingsTab::Models),
        ),
        tab_chip(
            "安全",
            app.settings_tab == SettingsTab::Safety,
            mode,
            Message::SetSettingsTab(SettingsTab::Safety),
        ),
        tab_chip(
            "循环",
            app.settings_tab == SettingsTab::LoopControl,
            mode,
            Message::SetSettingsTab(SettingsTab::LoopControl),
        ),
        tab_chip(
            "config.toml",
            app.settings_tab == SettingsTab::RawConfig,
            mode,
            Message::SetSettingsTab(SettingsTab::RawConfig),
        ),
        tab_chip(
            "更新",
            app.settings_tab == SettingsTab::Updates,
            mode,
            Message::SetSettingsTab(SettingsTab::Updates),
        ),
    ]
    .spacing(4);

    let body = match app.settings_tab {
        SettingsTab::Providers => view_providers(app),
        SettingsTab::Models => view_models(app),
        SettingsTab::Safety => view_safety(app),
        SettingsTab::LoopControl => view_loop_control(app),
        SettingsTab::RawConfig => view_raw_config(app),
        SettingsTab::Updates => view_updates(app),
    };

    let mut root = column![tabs, rule::horizontal(1).style(theme::subtle_rule(mode)),]
        .spacing(10)
        .width(Length::Fill)
        .height(Length::Fill);

    if let Some(err) = &app.config_load_error {
        let t = theme::tokens(mode);
        root = root.push(
            container(
                text(format!(
                    "⚠ config.toml 解析异常，表单保存已保护锁定，请切到「config.toml」修复：{err}"
                ))
                .size(11.5)
                .color(t.error),
            )
            .width(Length::Fill)
            .padding([7, 10])
            .style(theme::badge_style(t.error_soft, t.error, t.error)),
        );
    }

    root.push(body).into()
}

fn view_providers(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let selected_provider_type = PROVIDER_TYPES
        .iter()
        .copied()
        .find(|&p| p == app.provider_type_input.trim())
        .or(Some("openai"));

    let add_form = container(
        column![
            text("新增 / 更新模型供应商").size(13).color(t.text_primary),
            row![
                text_input("ID（如 deepseek / anthropic）", &app.provider_id_input)
                    .on_input(Message::ProviderIdChanged)
                    .padding([6, 9])
                    .size(12.5)
                    .style(theme::input_style(mode))
                    .width(Length::FillPortion(1)),
                pick_list(PROVIDER_TYPES, selected_provider_type, |choice| {
                    Message::ProviderTypeChanged(choice.to_string())
                })
                .padding([6, 9])
                .text_size(12.5)
                .width(Length::FillPortion(1))
                .style(theme::ghost_pick_list_style(mode))
                .menu_style(theme::pick_list_menu_style(mode)),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            text_input(
                "Base URL（如 https://api.deepseek.com/v1）",
                &app.provider_base_url_input
            )
            .on_input(Message::ProviderBaseUrlChanged)
            .padding([6, 9])
            .size(12.5)
            .style(theme::input_style(mode)),
            text_input("API Key（留空则保留原 Key）", &app.provider_api_key_input)
                .on_input(Message::ProviderApiKeyChanged)
                .secure(true)
                .padding([6, 9])
                .size(12.5)
                .style(theme::input_style(mode)),
            row![
                button(text("保存供应商").size(12.5))
                    .padding([6, 14])
                    .style(theme::primary_button(mode))
                    .on_press(Message::SaveProvider),
                button(text("查询余额 / 配额").size(12.5))
                    .padding([6, 12])
                    .style(theme::secondary_button(mode))
                    .on_press(Message::FetchProviderUsage),
                button(text("重新加载").size(12))
                    .padding([6, 10])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ReloadSettings),
            ]
            .spacing(6),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(12)
    .style(theme::surface_card(mode, 8.0));

    let mut content = column![add_form].spacing(10).width(Length::Fill);

    // Live provider balance cards
    if !app.provider_usage.entries.is_empty() {
        let mut usage_col = column![row![
            text("实时余额 / 订阅配额").size(12.5).color(t.text_primary),
            space::horizontal(),
            text(format!("更新于 {}", app.provider_usage.fetched_at))
                .size(11)
                .font(theme::mono_font())
                .color(t.text_muted),
        ],]
        .spacing(6);

        for entry in &app.provider_usage.entries {
            usage_col = usage_col.push(
                row![
                    text(format!("{} ({})", entry.label, entry.provider_id))
                        .size(12)
                        .color(t.text_secondary),
                    space::horizontal(),
                    text(entry.summary.as_str())
                        .size(12)
                        .font(theme::mono_font())
                        .color(if entry.is_error { t.error } else { t.success }),
                ]
                .align_y(Alignment::Center),
            );
        }

        content = content.push(
            container(usage_col)
                .width(Length::Fill)
                .padding(10)
                .style(theme::code_box(mode)),
        );
    }

    // Configured providers list
    let mut keys: Vec<&String> = app.raw_config.providers.keys().collect();
    keys.sort();

    if keys.is_empty() {
        content = content.push(
            text("尚未配置任何供应商，请先添加供应商或编辑 config.toml。")
                .size(12.5)
                .color(t.text_muted),
        );
    } else {
        for id in keys {
            let p = &app.raw_config.providers[id];
            let masked_key = mask_api_key(p.api_key.as_deref());
            content = content.push(
                container(
                    column![
                        row![
                            text(truncate_display_width(id, 22))
                                .size(13)
                                .font(theme::mono_font())
                                .color(t.text_primary),
                            status_pill(
                                p.provider_type.clone(),
                                t.accent_soft,
                                t.text_secondary,
                                t.border,
                            ),
                            space::horizontal(),
                            button(text("编辑").size(11.5))
                                .padding([3, 8])
                                .style(theme::secondary_button(mode))
                                .on_press(Message::EditProvider(id.clone())),
                            button(text("删除").size(11.5))
                                .padding([3, 8])
                                .style(theme::danger_button(mode))
                                .on_press(Message::RemoveProvider(id.clone())),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                        text(format!(
                            "URL: {}   Key: {}",
                            p.base_url.as_deref().unwrap_or("(默认)"),
                            masked_key
                        ))
                        .size(11.5)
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

    scrollable(content)
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode))
        .into()
}

fn view_models(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let add_form = container(
        column![
            text("新增 / 更新模型别名").size(13).color(t.text_primary),
            row![
                text_input("别名（如 deepseek-chat）", &app.model_alias_input)
                    .on_input(Message::ModelAliasChanged)
                    .padding([6, 9])
                    .size(12.5)
                    .style(theme::input_style(mode))
                    .width(Length::FillPortion(1)),
                text_input("所属供应商 ID", &app.model_provider_input)
                    .on_input(Message::ModelProviderChanged)
                    .padding([6, 9])
                    .size(12.5)
                    .style(theme::input_style(mode))
                    .width(Length::FillPortion(1)),
            ]
            .spacing(6),
            row![
                text_input("远端模型名（如 deepseek-chat）", &app.model_wire_name_input)
                    .on_input(Message::ModelWireNameChanged)
                    .padding([6, 9])
                    .size(12.5)
                    .style(theme::input_style(mode))
                    .width(Length::FillPortion(2)),
                text_input("上下文窗口", &app.model_context_input)
                    .on_input(Message::ModelContextChanged)
                    .padding([6, 9])
                    .size(12.5)
                    .style(theme::input_style(mode))
                    .width(Length::FillPortion(1)),
            ]
            .spacing(6),
            button(text("保存模型").size(12.5))
                .padding([6, 14])
                .style(theme::primary_button(mode))
                .on_press(Message::SaveModel),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(12)
    .style(theme::surface_card(mode, 8.0));

    let mut content = column![add_form].spacing(10).width(Length::Fill);

    let mut aliases: Vec<&String> = app.raw_config.models.keys().collect();
    aliases.sort();
    let default_model = app.raw_config.default_model.as_deref().unwrap_or("");

    for alias in aliases {
        let m = &app.raw_config.models[alias];
        let is_default = alias == default_model;
        content = content.push(
            container(
                column![
                    row![
                        text(truncate_display_width(alias, 26))
                            .size(12.5)
                            .font(theme::mono_font())
                            .color(t.text_primary),
                        if is_default {
                            status_pill("默认".to_string(), t.success_soft, t.success, t.success)
                        } else {
                            status_pill(
                                truncate_display_width(&m.provider, 12),
                                t.accent_soft,
                                t.text_secondary,
                                t.border,
                            )
                        },
                        space::horizontal(),
                        button(text("编辑").size(11.5))
                            .padding([3, 7])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::EditModel(alias.clone())),
                        if !is_default {
                            button(text("设为默认").size(11.5))
                                .padding([3, 7])
                                .style(theme::secondary_button(mode))
                                .on_press(Message::SetDefaultModelConfig(alias.clone()))
                        } else {
                            button(text("默认").size(11.5))
                                .padding([3, 7])
                                .style(theme::ghost_button(mode, false))
                        },
                        button(text("删除").size(11.5))
                            .padding([3, 7])
                            .style(theme::danger_button(mode))
                            .on_press(Message::RemoveModel(alias.clone())),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                    text(format!(
                        "{} / {} · context {}",
                        m.provider,
                        m.model,
                        m.max_context_size.unwrap_or(128_000)
                    ))
                    .size(11.5)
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

    scrollable(content)
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode))
        .into()
}

fn view_safety(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let cur_perm = app
        .raw_config
        .default_permission_mode
        .unwrap_or(PermissionMode::Manual);
    let cur_sandbox = app
        .raw_config
        .default_file_sandbox
        .unwrap_or(FileSandboxMode::WorkspaceWrite);

    let perm_card = container(
        column![
            text("默认工具审批模式").size(13.5).color(t.text_primary),
            text("控制 Bash 与文件写入等敏感操作是否需要弹窗审批。")
                .size(12)
                .color(t.text_muted),
            row![
                tab_chip(
                    "手动确认",
                    cur_perm == PermissionMode::Manual,
                    mode,
                    Message::SetDefaultPermissionConfig(PermissionMode::Manual),
                ),
                tab_chip(
                    "自动放行非敏感",
                    cur_perm == PermissionMode::Auto,
                    mode,
                    Message::SetDefaultPermissionConfig(PermissionMode::Auto),
                ),
                tab_chip(
                    "完全放行 (YOLO)",
                    cur_perm == PermissionMode::Yolo,
                    mode,
                    Message::SetDefaultPermissionConfig(PermissionMode::Yolo),
                ),
            ]
            .spacing(6),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(12)
    .style(theme::surface_card(mode, 8.0));

    let sandbox_card = container(
        column![
            text("文件沙箱边界 (FileSandboxMode)")
                .size(13.5)
                .color(t.text_primary),
            text("硬性文件边界，即使 YOLO 模式也受此约束。")
                .size(12)
                .color(t.text_muted),
            row![
                tab_chip(
                    "只读 (ReadOnly)",
                    cur_sandbox == FileSandboxMode::ReadOnly,
                    mode,
                    Message::SetDefaultSandboxConfig(FileSandboxMode::ReadOnly),
                ),
                tab_chip(
                    "工作区可写",
                    cur_sandbox == FileSandboxMode::WorkspaceWrite,
                    mode,
                    Message::SetDefaultSandboxConfig(FileSandboxMode::WorkspaceWrite),
                ),
                tab_chip(
                    "全盘读写",
                    cur_sandbox == FileSandboxMode::FullAccess,
                    mode,
                    Message::SetDefaultSandboxConfig(FileSandboxMode::FullAccess),
                ),
            ]
            .spacing(6),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(12)
    .style(theme::surface_card(mode, 8.0));

    let appearance_card = container(
        row![
            column![
                text("界面主题").size(13.5).color(t.text_primary),
                text(format!("当前：{}主题（原生 GPU 渲染）", mode.label()))
                    .size(12)
                    .color(t.text_muted),
            ]
            .spacing(3),
            space::horizontal(),
            button(text("切换深色 / 浅色").size(12.5))
                .padding([6, 14])
                .style(theme::secondary_button(mode))
                .on_press(Message::ToggleTheme),
        ]
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding(12)
    .style(theme::surface_card(mode, 8.0));

    scrollable(column![perm_card, sandbox_card, appearance_card].spacing(10))
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode))
        .into()
}

fn view_loop_control(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    container(
        column![
            text("Agent 循环与重试控制")
                .size(13.5)
                .color(t.text_primary),
            text("与 LMcode CLI 共用 ~/.lmcode/config.toml 的 [loop_control] 配置段。")
                .size(12)
                .color(t.text_muted),
            row![
                text("单轮最大步数 (max_steps_per_turn)")
                    .size(12.5)
                    .color(t.text_secondary)
                    .width(Length::Fill),
                text_input("50", &app.loop_max_steps_input)
                    .on_input(Message::LoopMaxStepsChanged)
                    .padding([6, 10])
                    .size(12.5)
                    .width(Length::Fixed(100.0))
                    .style(theme::input_style(mode)),
            ]
            .align_y(Alignment::Center),
            row![
                text("单步最大重试次数 (max_retries_per_step)")
                    .size(12.5)
                    .color(t.text_secondary)
                    .width(Length::Fill),
                text_input("3", &app.loop_max_retries_input)
                    .on_input(Message::LoopMaxRetriesChanged)
                    .padding([6, 10])
                    .size(12.5)
                    .width(Length::Fixed(100.0))
                    .style(theme::input_style(mode)),
            ]
            .align_y(Alignment::Center),
            button(text("保存并热重载").size(12.5))
                .padding([6, 14])
                .style(theme::primary_button(mode))
                .on_press(Message::SaveLoopControl),
        ]
        .spacing(12),
    )
    .width(Length::Fill)
    .padding(14)
    .style(theme::surface_card(mode, 8.0))
    .into()
}

fn view_raw_config(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let path = default_config_path();

    column![
        row![
            text(path.display().to_string())
                .size(11.5)
                .font(theme::mono_font())
                .color(t.text_muted),
            space::horizontal(),
            button(text("打开位置").size(11.5))
                .padding([3, 8])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::RevealInExplorer(path)),
        ]
        .align_y(Alignment::Center),
        text_editor(&app.raw_config_editor)
            .on_action(Message::RawConfigAction)
            .font(theme::mono_font())
            .height(Length::Fill)
            .padding(10)
            .size(12.5)
            .style(theme::editor_style(mode)),
        row![
            button(text("校验并原子保存").size(12.5))
                .padding([6, 14])
                .style(theme::primary_button(mode))
                .on_press(Message::SaveRawConfig),
            button(text("放弃修改并重新读取").size(12))
                .padding([6, 12])
                .style(theme::secondary_button(mode))
                .on_press(Message::ReloadSettings),
        ]
        .spacing(8),
    ]
    .spacing(8)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn view_updates(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut card = column![
        row![
            text("LMCODE Desktop (Pure Rust GPU)")
                .size(15)
                .color(t.text_primary),
            space::horizontal(),
            status_pill(
                format!("v{CURRENT_VERSION}"),
                t.accent_soft,
                t.text_primary,
                t.border_strong,
            ),
        ]
        .align_y(Alignment::Center),
        text("架构：iced 0.14 (wgpu DX12/Vulkan + tiny-skia) · lmcode-core 进程内运行 · 零 Electron / 零 WebView2 / 零 Node.js。")
            .size(12)
            .color(t.text_muted),
    ]
    .spacing(10);

    match &app.update_status {
        UpdateStatus::Idle => {
            card = card.push(
                button(text("检查 GitHub Release 更新").size(12.5))
                    .padding([7, 14])
                    .style(theme::primary_button(mode))
                    .on_press(Message::CheckUpdates),
            );
        }
        UpdateStatus::Checking => {
            card = card.push(text("正在检查最新版本...").size(12.5).color(t.warning));
        }
        UpdateStatus::UpToDate => {
            card = card.push(
                row![
                    status_pill(
                        "已是最新版本".to_string(),
                        t.success_soft,
                        t.success,
                        t.success
                    ),
                    button(text("重新检查").size(12))
                        .padding([5, 12])
                        .style(theme::secondary_button(mode))
                        .on_press(Message::CheckUpdates),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }
        UpdateStatus::Available(info) => {
            card = card
                .push(status_pill(
                    format!("发现新版本 v{}", info.version),
                    t.success_soft,
                    t.success,
                    t.success,
                ))
                .push(
                    container(
                        text(if info.notes.trim().is_empty() {
                            "查看 GitHub Release 了解本次更新内容。"
                        } else {
                            info.notes.as_str()
                        })
                        .size(12)
                        .color(t.text_secondary),
                    )
                    .width(Length::Fill)
                    .padding(10)
                    .style(theme::code_box(mode)),
                )
                .push(
                    row![
                        button(text("下载更新（含 SHA-256 校验）").size(12.5))
                            .padding([7, 14])
                            .style(theme::primary_button(mode))
                            .on_press(Message::DownloadUpdate),
                        button(text("打开 Release 页面").size(12))
                            .padding([7, 12])
                            .style(theme::secondary_button(mode))
                            .on_press(Message::OpenUrl(info.html_url.clone())),
                    ]
                    .spacing(8),
                );
        }
        UpdateStatus::Downloading { version } => {
            card = card.push(
                text(format!("正在下载 v{version} 并校验 SHA-256..."))
                    .size(12.5)
                    .color(t.warning),
            );
        }
        UpdateStatus::ReadyToInstall { version, .. } => {
            card = card.push(
                row![
                    status_pill(
                        format!("v{version} 已就绪"),
                        t.success_soft,
                        t.success,
                        t.success,
                    ),
                    button(text("立即启动安装程序").size(12.5))
                        .padding([7, 14])
                        .style(theme::success_button(mode))
                        .on_press(Message::InstallUpdate),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }
        UpdateStatus::Error(err) => {
            card = card.push(text(err.as_str()).size(12).color(t.error)).push(
                button(text("重试检查").size(12))
                    .padding([6, 12])
                    .style(theme::secondary_button(mode))
                    .on_press(Message::CheckUpdates),
            );
        }
    }

    scrollable(
        container(card)
            .width(Length::Fill)
            .padding(14)
            .style(theme::surface_card(mode, 10.0)),
    )
    .height(Length::Fill)
    .style(theme::subtle_scrollable(mode))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_api_key_handles_non_ascii_without_panicking() {
        assert_eq!(
            mask_api_key(Some("密钥测试字符串123456")),
            "密钥测试••••3456"
        );
        assert_eq!(
            mask_api_key(Some("🔑🎉🚀✨🌟💫🔥⚡🎯")),
            "🔑🎉🚀✨••••💫🔥⚡🎯"
        );
        assert_eq!(mask_api_key(Some("short")), "••••••");
        assert_eq!(mask_api_key(Some("   ")), "未设置");
        assert_eq!(mask_api_key(None), "未设置");
    }
}
