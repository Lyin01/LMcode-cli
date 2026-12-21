//! Full-Screen Claude Desktop Settings Center:
//! 248px left vertical navigation rail with search + categorized sections,
//! paired with a spacious centered editorial content canvas covering:
//! General & Appearance (visual Dark/Light theme previews, font scale, send key,
//! thinking budget, anchored bootstrap), Providers (enable/disable togglers,
//! presets, API format hints, show/hide & clear key, Vertex AI, live balance),
//! Models (search, provider picker, display name, context/output, capabilities),
//! Safety & Permission Rules (`[[permission.rules]]`), Computer Use (`[computer_use]`),
//! Loop & Context Control (`[loop_control]`), Extensions (MCP/Skills), Memory,
//! LAN Remote, LMD Purge, full-height Raw `config.toml`, and About & Updates.

use std::fmt;

use iced::widget::{
    button, checkbox, column, container, pick_list, row, rule, scrollable, space, text,
    text_editor, text_input, toggler,
};
use iced::{Alignment, Color, Element, Length, Padding};
use lmcode_core::config::{
    ComputerUsePermissionMode, FileSandboxMode, PermissionMode, RuleDecision, default_config_path,
};

use crate::services::updater::{CURRENT_VERSION, UpdateStatus};
use crate::state::{App, Message, SETTINGS_SCROLL_ID, SettingsTab};
use crate::theme::{self, ThemeMode};
use crate::views::{
    icon_tooltip, icons, panels, purge_panel, remote_panel, status_pill, truncate_display_width,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderTypeOption {
    value: &'static str,
    label: &'static str,
    endpoint_hint: &'static str,
}

const PROVIDER_TYPES: &[ProviderTypeOption] = &[
    ProviderTypeOption {
        value: "openai",
        label: "OpenAI Chat Completions",
        endpoint_hint: "兼容端点：/v1/chat/completions（DeepSeek / Moonshot / 通用中转）",
    },
    ProviderTypeOption {
        value: "anthropic",
        label: "Anthropic Messages",
        endpoint_hint: "原生端点：/v1/messages（Claude / Kimi Code / Anthropic 兼容）",
    },
    ProviderTypeOption {
        value: "openai_responses",
        label: "OpenAI Responses API",
        endpoint_hint: "端点：/v1/responses（OpenAI GPT-5 / Codex / Reasoning）",
    },
    ProviderTypeOption {
        value: "google-genai",
        label: "Google GenAI (Gemini)",
        endpoint_hint: "端点：/v1beta/models（Gemini Developer API）",
    },
    ProviderTypeOption {
        value: "vertexai",
        label: "Google Cloud Vertex AI",
        endpoint_hint: "需配置 GCP Project、Region 与服务账号凭据路径",
    },
    ProviderTypeOption {
        value: "lmcode",
        label: "LMcode 官方托管",
        endpoint_hint: "内置托管网关，直接使用默认端点与凭据",
    },
];

impl fmt::Display for ProviderTypeOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label)
    }
}

fn provider_type_short(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "openai" | "openai_legacy" | "openai-compatible" => "OpenAI",
        "anthropic" => "Anthropic",
        "openai_responses" => "Responses",
        "google-genai" | "gemini" | "google" => "Gemini",
        "vertexai" => "Vertex",
        "lmcode" => "LMcode",
        _ => "自定义",
    }
}

fn canonical_provider_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "anthropic" => "anthropic",
        "openai_responses" => "openai_responses",
        "google-genai" | "gemini" | "google" => "google-genai",
        "vertexai" => "vertexai",
        "lmcode" => "lmcode",
        _ => "openai",
    }
}

fn provider_endpoint_hint(raw: &str) -> &'static str {
    let norm = canonical_provider_type(raw);
    PROVIDER_TYPES
        .iter()
        .find(|opt| opt.value == norm)
        .map(|opt| opt.endpoint_hint)
        .unwrap_or("输入完整 API Base URL，例如 https://api.openai.com/v1")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecisionOption(RuleDecision);

impl DecisionOption {
    const ALL: [Self; 3] = [
        Self(RuleDecision::Deny),
        Self(RuleDecision::Allow),
        Self(RuleDecision::Ask),
    ];
}

impl fmt::Display for DecisionOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            RuleDecision::Deny => f.write_str("拒绝 (deny)"),
            RuleDecision::Allow => f.write_str("允许 (allow)"),
            RuleDecision::Ask => f.write_str("询问 (ask)"),
        }
    }
}

type SettingsNavGroup = (&'static str, &'static [(SettingsTab, &'static [u8])]);

pub fn view_fullscreen(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;

    row![
        view_nav_rail(app),
        rule::vertical(1).style(theme::subtle_rule(mode)),
        view_content_canvas(app),
    ]
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn view_nav_rail(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let q = app.settings_search.trim().to_ascii_lowercase();
    let has_update = matches!(
        app.update_status,
        UpdateStatus::Available(_) | UpdateStatus::ReadyToInstall { .. }
    );

    let back_btn = button(
        row![
            icons::icon(icons::ARROW_LEFT, 14.5, t.text_secondary),
            text("返回对话").size(13).color(t.text_primary),
            space::horizontal(),
            text("Esc")
                .size(10.5)
                .font(theme::mono_font())
                .color(t.text_muted),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([7, 10])
    .style(theme::ghost_button(mode, false))
    .on_press(Message::ClosePanel);

    let mut search_row = row![
        icons::icon(icons::SEARCH, 13.0, t.text_muted),
        text_input("搜索设置项...", &app.settings_search)
            .on_input(Message::SettingsSearchChanged)
            .padding([5, 2])
            .size(12.5)
            .style(theme::borderless_input_style(mode))
            .width(Length::Fill),
    ]
    .spacing(7)
    .align_y(Alignment::Center);
    if !app.settings_search.is_empty() {
        search_row = search_row.push(
            button(icons::icon(icons::CLOSE_X, 12.0, t.text_muted))
                .padding([2, 4])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::SettingsSearchChanged(String::new())),
        );
    }
    let search_pill = container(search_row)
        .width(Length::Fill)
        .padding([2, 10])
        .style(theme::search_pill_box(mode));

    let groups: &[SettingsNavGroup] = &[
        (
            "常规",
            &[
                (SettingsTab::General, icons::SLIDERS),
                (SettingsTab::Providers, icons::KEY),
                (SettingsTab::Models, icons::LAYERS),
            ],
        ),
        (
            "Agent 与安全",
            &[
                (SettingsTab::Safety, icons::SHIELD),
                (SettingsTab::ComputerUse, icons::MONITOR),
                (SettingsTab::LoopControl, icons::GAUGE),
            ],
        ),
        (
            "扩展与连接",
            &[
                (SettingsTab::Extensions, icons::BLOCKS),
                (SettingsTab::Memory, icons::BOOK_OPEN),
                (SettingsTab::Remote, icons::WIFI),
                (SettingsTab::Purge, icons::FLASK),
            ],
        ),
        (
            "系统与高级",
            &[
                (SettingsTab::RawConfig, icons::FILE_CODE),
                (SettingsTab::Updates, icons::INFO),
            ],
        ),
    ];

    let mut nav_col = column![].spacing(4).width(Length::Fill);
    let mut matched_any = false;

    for (group_title, items) in groups {
        let visible: Vec<_> = items
            .iter()
            .copied()
            .filter(|(tab, _)| tab.matches_query(&q))
            .collect();
        if visible.is_empty() {
            continue;
        }
        matched_any = true;
        nav_col = nav_col.push(
            container(text(*group_title).size(11).color(t.text_muted)).padding(Padding {
                top: 10.0,
                right: 10.0,
                bottom: 3.0,
                left: 10.0,
            }),
        );
        for (tab, icon_bytes) in visible {
            let active = app.settings_tab == tab;
            let icon_color = if active {
                t.claude_accent
            } else {
                t.text_muted
            };
            let mut item_row = row![
                icons::icon(icon_bytes, 15.0, icon_color),
                text(tab.title()).size(13).color(if active {
                    t.text_primary
                } else {
                    t.text_secondary
                }),
                space::horizontal(),
            ]
            .spacing(10)
            .align_y(Alignment::Center)
            .width(Length::Fill);

            if tab == SettingsTab::Updates && has_update {
                item_row = item_row.push(text("●").size(9).color(t.success));
            } else if tab == SettingsTab::Providers {
                let count = app.raw_config.providers.len();
                if count > 0 {
                    item_row = item_row.push(
                        text(count.to_string())
                            .size(11)
                            .font(theme::mono_font())
                            .color(t.text_muted),
                    );
                }
            } else if tab == SettingsTab::Models {
                let count = app.raw_config.models.len();
                if count > 0 {
                    item_row = item_row.push(
                        text(count.to_string())
                            .size(11)
                            .font(theme::mono_font())
                            .color(t.text_muted),
                    );
                }
            }

            nav_col = nav_col.push(
                button(item_row)
                    .width(Length::Fill)
                    .padding([8, 10])
                    .style(theme::settings_nav_button(mode, active))
                    .on_press(Message::SetSettingsTab(tab)),
            );
        }
    }

    if !matched_any {
        nav_col = nav_col.push(
            container(text("未找到匹配的设置分类").size(12).color(t.text_muted))
                .padding([20, 10])
                .center_x(Length::Fill),
        );
    }

    let nav_scroll = scrollable(container(nav_col).padding(Padding {
        top: 0.0,
        right: 6.0,
        bottom: 8.0,
        left: 0.0,
    }))
    .direction(scrollable::Direction::Vertical(
        scrollable::Scrollbar::new().width(4).scroller_width(4),
    ))
    .height(Length::Fill)
    .style(theme::subtle_scrollable(mode));

    let footer = column![
        button(
            row![
                icons::icon(icons::FOLDER_OPEN, 14.0, t.text_muted),
                text("打开配置目录").size(12.5).color(t.text_secondary),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([7, 10])
        .style(theme::ghost_button(mode, false))
        .on_press(Message::OpenConfigDir),
        row![
            text(format!("LMCODE v{CURRENT_VERSION}"))
                .size(11)
                .font(theme::mono_font())
                .color(t.text_muted),
            space::horizontal(),
            text("Rust GPU")
                .size(10.5)
                .font(theme::mono_font())
                .color(t.claude_accent),
        ]
        .padding([4, 10]),
    ]
    .spacing(4);

    let rail = column![
        back_btn,
        container(text("设置").size(20).color(t.text_primary)).padding([4, 10]),
        search_pill,
        nav_scroll,
        rule::horizontal(1).style(theme::subtle_rule(mode)),
        footer,
    ]
    .spacing(8)
    .padding([14, 12])
    .width(Length::Fill)
    .height(Length::Fill);

    container(rail)
        .width(Length::Fixed(248.0))
        .height(Length::Fill)
        .style(theme::sidebar_style(mode))
        .into()
}

fn view_content_canvas(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let tab = app.settings_tab;

    let mut header_actions = row![].spacing(6).align_y(Alignment::Center);
    if matches!(
        tab,
        SettingsTab::General
            | SettingsTab::Providers
            | SettingsTab::Models
            | SettingsTab::Safety
            | SettingsTab::ComputerUse
            | SettingsTab::LoopControl
    ) {
        header_actions = header_actions.push(
            button(
                row![
                    icons::icon(icons::REFRESH_CW, 13.0, t.text_secondary),
                    text("重新加载").size(12).color(t.text_secondary),
                ]
                .spacing(5)
                .align_y(Alignment::Center),
            )
            .padding([6, 10])
            .style(theme::ghost_button(mode, false))
            .on_press(Message::ReloadSettings),
        );
    }
    header_actions = header_actions.push(
        button(
            row![
                icons::icon(icons::CLOSE_X, 14.0, t.text_secondary),
                text("完成").size(12.5).color(t.text_primary),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .padding([6, 12])
        .style(theme::subtle_chip_button(mode))
        .on_press(Message::ClosePanel),
    );

    let header = container(
        row![
            column![
                text(tab.title()).size(20).color(t.text_primary),
                text(tab.subtitle()).size(12.5).color(t.text_muted),
            ]
            .spacing(3),
            space::horizontal(),
            header_actions,
        ]
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([16, 36]);

    let mut canvas_col = column![header, rule::horizontal(1).style(theme::subtle_rule(mode)),]
        .width(Length::Fill)
        .height(Length::Fill);

    if let Some(err) = &app.config_load_error {
        canvas_col = canvas_col.push(
            container(
                row![
                    text(format!("config.toml 解析异常：{err}"))
                        .size(12)
                        .color(t.error)
                        .width(Length::Fill),
                    button(text("前往原始配置修复").size(12))
                        .padding([5, 10])
                        .style(theme::danger_button(mode))
                        .on_press(Message::SetSettingsTab(SettingsTab::RawConfig)),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([10, 36])
            .style(theme::badge_style(
                t.error_soft,
                t.error,
                Color::TRANSPARENT,
            )),
        );
    }

    // Embedded full-height views (RawConfig / Extensions / Memory / Purge) vs editorial scrolling pages.
    let body: Element<'_, Message> = match tab {
        SettingsTab::RawConfig => container(view_raw_config(app))
            .max_width(980.0)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding([20, 36])
            .into(),
        SettingsTab::Extensions => container(panels::view_extensions(app))
            .max_width(920.0)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding([20, 36])
            .into(),
        SettingsTab::Memory => container(panels::view_memory(app))
            .max_width(920.0)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding([20, 36])
            .into(),
        SettingsTab::Purge => container(purge_panel::view(app))
            .max_width(960.0)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding([20, 36])
            .into(),
        SettingsTab::Remote => container(remote_panel::view(app))
            .max_width(780.0)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding([20, 36])
            .into(),
        _ => {
            let inner = match tab {
                SettingsTab::General => view_general(app),
                SettingsTab::Providers => view_providers(app),
                SettingsTab::Models => view_models(app),
                SettingsTab::Safety => view_safety(app),
                SettingsTab::ComputerUse => view_computer_use(app),
                SettingsTab::LoopControl => view_loop_control(app),
                SettingsTab::Updates => view_updates(app),
                _ => unreachable!(),
            };
            scrollable(
                container(container(inner).max_width(780.0).width(Length::Fill))
                    .width(Length::Fill)
                    .padding([24, 36])
                    .center_x(Length::Fill),
            )
            .id(iced::widget::Id::new(SETTINGS_SCROLL_ID))
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode))
            .into()
        }
    };

    canvas_col = canvas_col.push(
        container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill),
    );

    container(canvas_col)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::base_bg(mode))
        .into()
}

// ── Section 1: General & Appearance ─────────────────────────────────────────

fn view_general(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    // 1. Visual Theme Preview Cards (Claude Desktop style)
    let theme_cards = row![
        theme_preview_card(
            mode,
            ThemeMode::Dark,
            "深色 · 暖炭黑",
            "低眩光暖炭色画布，适合长时间专注编程",
        ),
        theme_preview_card(
            mode,
            ThemeMode::Light,
            "浅色 · 暖米白",
            "Claude 经典纸感暖米白，日间阅读清透柔和",
        ),
    ]
    .spacing(14)
    .width(Length::Fill);

    // 2. Reading & Interaction Preferences Group
    let cur_scale = app.persisted.font_scale;
    let scale_seg = container(
        row![
            font_scale_btn(mode, "紧凑", 0.92, (cur_scale - 0.92).abs() < 0.04),
            font_scale_btn(mode, "标准", 1.00, (cur_scale - 1.00).abs() < 0.04),
            font_scale_btn(mode, "舒适", 1.12, (cur_scale - 1.12).abs() < 0.05),
        ]
        .spacing(2),
    )
    .padding(3)
    .style(theme::segment_container(mode));

    let send_hint = if app.persisted.send_with_ctrl_enter {
        "当前：Ctrl+Enter 发送消息，Enter 换行"
    } else {
        "当前：Enter 发送消息，Shift+Enter 换行（推荐）"
    };

    let prefs_group = container(
        column![
            setting_row(
                mode,
                "对话排版字号",
                "按比例缩放对话正文、气泡与输入框字号",
                scale_seg.into(),
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            setting_row(
                mode,
                "使用 Ctrl+Enter 发送消息",
                send_hint,
                toggler(app.persisted.send_with_ctrl_enter)
                    .on_toggle(Message::ToggleSendWithCtrlEnter)
                    .size(22.0)
                    .style(theme::claude_toggler(mode))
                    .into(),
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            setting_row(
                mode,
                "显示欢迎页快捷提示词",
                "在空白新对话的输入框下方展示常用任务起步卡片",
                toggler(app.persisted.show_welcome_starters)
                    .on_toggle(Message::ToggleWelcomeStarters)
                    .size(22.0)
                    .style(theme::claude_toggler(mode))
                    .into(),
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            setting_row(
                mode,
                "首轮锚定引导 (Anchored Bootstrap)",
                "写入 config.toml 供 CLI / 旧版桌面端读取（当前 Rust 桌面运行时默认保留全量工具）",
                toggler(app.anchored_bootstrap_enabled())
                    .on_toggle(Message::ToggleAnchoredBootstrap)
                    .size(22.0)
                    .style(theme::claude_toggler(mode))
                    .into(),
            ),
        ]
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .style(theme::settings_group_card(mode));

    // 3. Thinking Depth Budget Radio Cards
    let thinking_opts: &[(&str, &str, &str)] = &[
        ("off", "关闭推理 (off)", "直接输出回答，响应速度最快"),
        (
            "low",
            "轻度思考 (low)",
            "少量推理预算，适合日常问答与轻量改写",
        ),
        (
            "medium",
            "均衡思考 (medium)",
            "兼顾推理质量与响应速度，适合多数工程任务",
        ),
        (
            "high",
            "深度思考 (high)",
            "充分展开分析与验证，适合复杂架构与排错",
        ),
        (
            "max",
            "极致推理 (max)",
            "最大化思维链预算，攻克高难度疑难问题",
        ),
    ];
    let active_thinking = app
        .persisted
        .default_thinking
        .as_deref()
        .unwrap_or(&app.snapshot.thinking);
    let mut thinking_col = column![].spacing(8).width(Length::Fill);
    for (val, title, desc) in thinking_opts {
        let selected = active_thinking.eq_ignore_ascii_case(val);
        thinking_col = thinking_col.push(radio_option_card(
            mode,
            title,
            desc,
            selected,
            Message::SetDefaultThinkingConfig((*val).to_string()),
        ));
    }

    // 4. Embedded Keyboard Shortcuts Summary Card
    let key_pairs: &[(&str, &str)] = &[
        ("Ctrl + K", "命令面板：速切会话、模型与功能面板"),
        ("Ctrl + ,", "打开 / 关闭全屏设置中心"),
        ("Ctrl + B", "展开 / 收起左侧边栏"),
        ("Ctrl + N / Ctrl + Shift + N", "新建对话 / 新建独立窗口"),
        ("Ctrl + F", "在当前对话内搜索消息"),
        ("Ctrl + Shift + G / Ctrl + `", "打开 Git 审查 / 项目终端"),
        ("Ctrl + V / Ctrl + Shift + V", "智能粘贴图片或文本"),
        ("Esc", "关闭弹窗或设置 / 中断当前生成"),
    ];
    let mut shortcuts_col = column![].width(Length::Fill);
    for (idx, (combo, desc)) in key_pairs.iter().enumerate() {
        if idx > 0 {
            shortcuts_col = shortcuts_col.push(rule::horizontal(1).style(theme::subtle_rule(mode)));
        }
        shortcuts_col = shortcuts_col.push(
            container(
                row![
                    text(*desc)
                        .size(12.5)
                        .color(t.text_secondary)
                        .width(Length::Fill),
                    status_pill(
                        (*combo).to_string(),
                        t.bg_code,
                        t.text_primary,
                        t.border_strong,
                    ),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([10, 16]),
        );
    }

    column![
        row![
            section_heading(t, "外观主题", "选择最适合你工作环境的界面色彩"),
            space::horizontal(),
            status_pill(
                format!("当前：{}", mode.label()),
                t.claude_accent_soft,
                t.claude_accent,
                t.claude_accent,
            ),
        ]
        .align_y(Alignment::Center),
        theme_cards,
        section_heading(t, "交互与排版", "即时生效并自动保存到本地桌面配置"),
        prefs_group,
        section_heading(
            t,
            "默认思考深度预算",
            "同步写入 config.toml 与当前会话，支持推理的模型将按此档位执行",
        ),
        thinking_col,
        section_heading(t, "快捷键速查", "支持中文输入法环境下的全局快捷键"),
        container(shortcuts_col)
            .width(Length::Fill)
            .style(theme::settings_group_card(mode)),
    ]
    .spacing(16)
    .width(Length::Fill)
    .into()
}

fn theme_preview_card<'a>(
    current_mode: ThemeMode,
    target_mode: ThemeMode,
    title: &'a str,
    desc: &'a str,
) -> Element<'a, Message> {
    let selected = current_mode == target_mode;
    let cur_t = theme::tokens(current_mode);
    let preview_t = theme::tokens(target_mode);

    let mini_sidebar = container(
        column![
            container(space())
                .width(Length::Fill)
                .height(Length::Fixed(8.0))
                .style(theme::swatch_box(
                    preview_t.claude_accent,
                    Color::TRANSPARENT,
                    4.0,
                )),
            container(space())
                .width(Length::Fill)
                .height(Length::Fixed(5.0))
                .style(theme::swatch_box(
                    preview_t.bg_active,
                    Color::TRANSPARENT,
                    3.0,
                )),
            container(space())
                .width(Length::Fixed(30.0))
                .height(Length::Fixed(5.0))
                .style(theme::swatch_box(
                    preview_t.bg_hover,
                    Color::TRANSPARENT,
                    3.0,
                )),
        ]
        .spacing(5),
    )
    .width(Length::Fixed(52.0))
    .height(Length::Fill)
    .padding(7)
    .style(theme::swatch_box(
        preview_t.bg_sidebar,
        Color::TRANSPARENT,
        6.0,
    ));

    let mini_canvas = container(
        column![
            row![
                space::horizontal(),
                container(space())
                    .width(Length::Fixed(58.0))
                    .height(Length::Fixed(10.0))
                    .style(theme::swatch_box(
                        preview_t.bg_bubble,
                        Color::TRANSPARENT,
                        5.0,
                    )),
            ],
            container(space())
                .width(Length::Fixed(92.0))
                .height(Length::Fixed(6.0))
                .style(theme::swatch_box(
                    preview_t.text_muted,
                    Color::TRANSPARENT,
                    3.0,
                )),
            space::vertical(),
            container(
                row![
                    space::horizontal(),
                    container(space())
                        .width(Length::Fixed(12.0))
                        .height(Length::Fixed(12.0))
                        .style(theme::swatch_box(
                            preview_t.claude_accent,
                            Color::TRANSPARENT,
                            6.0,
                        )),
                ]
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fixed(20.0))
            .padding([4, 6])
            .style(theme::swatch_box(
                preview_t.bg_surface,
                preview_t.border,
                6.0,
            )),
        ]
        .spacing(6)
        .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .padding(8)
    .style(theme::swatch_box(
        preview_t.bg_base,
        Color::TRANSPARENT,
        6.0,
    ));

    let preview_window = container(
        row![mini_sidebar, mini_canvas]
            .spacing(2)
            .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fixed(86.0))
    .padding(4)
    .style(theme::swatch_box(
        preview_t.bg_base,
        preview_t.border_strong,
        9.0,
    ));

    let mut label_row = row![
        icons::icon(
            if target_mode == ThemeMode::Dark {
                icons::MOON
            } else {
                icons::SUN
            },
            14.5,
            if selected {
                cur_t.claude_accent
            } else {
                cur_t.text_muted
            },
        ),
        text(title).size(13.5).color(cur_t.text_primary),
        space::horizontal(),
    ]
    .spacing(7)
    .align_y(Alignment::Center);

    if selected {
        label_row = label_row.push(icons::icon(icons::CHECK, 15.0, cur_t.claude_accent));
    }

    button(
        column![
            preview_window,
            label_row,
            text(desc).size(11.5).color(cur_t.text_muted),
        ]
        .spacing(8)
        .width(Length::Fill),
    )
    .width(Length::FillPortion(1))
    .padding(12)
    .style(theme::radio_card_button(current_mode, selected))
    .on_press(Message::SetThemeMode(target_mode))
    .into()
}

fn font_scale_btn<'a>(
    mode: ThemeMode,
    label: &'a str,
    scale: f32,
    active: bool,
) -> Element<'a, Message> {
    let t = theme::tokens(mode);
    button(
        text(label)
            .size(12)
            .color(if active { t.text_primary } else { t.text_muted }),
    )
    .padding([5, 12])
    .style(theme::ghost_button(mode, active))
    .on_press(Message::SetFontScale(scale))
    .into()
}

// ── Section 2: Providers & Live Balance ─────────────────────────────────────

fn view_providers(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let mut content = column![].spacing(18).width(Length::Fill);

    // 1. Live Provider Balance / Quota Card
    let fetched_label = if app.provider_usage.fetched_at.is_empty() {
        "自动查询 DeepSeek / Moonshot / Kimi Code / OpenCode Go 等已启用供应商余额".to_string()
    } else {
        format!("上次刷新：{}", app.provider_usage.fetched_at)
    };
    let mut usage_col = column![
        row![
            column![
                text("供应商实时额度与余额").size(14).color(t.text_primary),
                text(fetched_label).size(11.5).color(t.text_muted),
            ]
            .spacing(2),
            space::horizontal(),
            button(
                row![
                    icons::icon(
                        icons::REFRESH_CW,
                        12.5,
                        if app.provider_usage_loading {
                            t.text_muted
                        } else {
                            t.text_primary
                        },
                    ),
                    text(if app.provider_usage_loading {
                        "查询中…"
                    } else {
                        "刷新余额"
                    })
                    .size(12)
                    .color(if app.provider_usage_loading {
                        t.text_muted
                    } else {
                        t.text_primary
                    }),
                ]
                .spacing(5)
                .align_y(Alignment::Center),
            )
            .padding([6, 12])
            .style(theme::subtle_chip_button(mode))
            .on_press_maybe((!app.provider_usage_loading).then_some(Message::FetchProviderUsage)),
        ]
        .align_y(Alignment::Center),
    ]
    .spacing(10);

    if app.provider_usage.entries.is_empty() {
        usage_col = usage_col.push(
            text("点击「刷新余额」拉取各 API 账户当前可用额度。")
                .size(12)
                .color(t.text_muted),
        );
    } else {
        for entry in &app.provider_usage.entries {
            let mut er = row![
                text(entry.provider_id.as_str())
                    .size(13)
                    .font(theme::mono_font())
                    .color(t.text_primary),
                status_pill(
                    entry.label.clone(),
                    t.accent_soft,
                    t.text_secondary,
                    t.border,
                ),
                space::horizontal(),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            let summary_color = if entry.is_error { t.error } else { t.success };
            er = er.push(
                text(truncate_display_width(&entry.summary, 48))
                    .size(12.5)
                    .font(theme::mono_font())
                    .color(summary_color),
            );
            usage_col = usage_col.push(er);
        }
    }

    content = content.push(
        container(usage_col)
            .width(Length::Fill)
            .padding([14, 16])
            .style(theme::settings_group_card(mode)),
    );

    // 2. Configured Providers List
    let mut keys: Vec<&String> = app.raw_config.providers.keys().collect();
    keys.sort();

    let mut list_col = column![].width(Length::Fill);
    if keys.is_empty() {
        list_col = list_col.push(
            container(
                text("尚未配置任何供应商。在下方选择一个预设或手动添加即可开始对话。")
                    .size(12.5)
                    .color(t.text_muted),
            )
            .padding([20, 16]),
        );
    } else {
        for (i, id) in keys.iter().enumerate() {
            if i > 0 {
                list_col = list_col.push(rule::horizontal(1).style(theme::subtle_rule(mode)));
            }
            let Some(p) = app.raw_config.providers.get(*id) else {
                continue;
            };
            let enabled = p.enabled != Some(false);
            let has_key = p.api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
            let model_count = app
                .raw_config
                .models
                .values()
                .filter(|m| &m.provider == *id)
                .count();
            let dot_color = if !enabled {
                t.text_muted
            } else if has_key || p.provider_type == "vertexai" || p.provider_type == "lmcode" {
                t.success
            } else {
                t.warning
            };
            let key_label = if has_key {
                "已配置 Key"
            } else if p.provider_type == "vertexai" {
                "Vertex 凭据"
            } else {
                "未填 Key"
            };
            let url_preview = p
                .base_url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("默认官方端点");

            let provider_id_clone = (*id).clone();
            let is_editing = app.provider_id_input.trim() == id.as_str();
            let rm_armed = app.is_confirm_armed(&format!("rm-provider:{id}"));
            let mut title_badges = row![
                text(id.as_str())
                    .size(13.5)
                    .font(theme::mono_font())
                    .color(if enabled {
                        t.text_primary
                    } else {
                        t.text_muted
                    }),
                status_pill(
                    provider_type_short(&p.provider_type).to_string(),
                    t.accent_soft,
                    t.text_secondary,
                    t.border,
                ),
                status_pill(
                    format!("{model_count} 模型"),
                    t.bg_code,
                    t.text_muted,
                    t.border,
                ),
                status_pill(
                    key_label.to_string(),
                    if has_key {
                        t.success_soft
                    } else {
                        t.warning_soft
                    },
                    if has_key { t.success } else { t.warning },
                    if has_key { t.success } else { t.warning },
                ),
            ]
            .spacing(6)
            .align_y(Alignment::Center);
            if is_editing {
                title_badges = title_badges.push(status_pill(
                    "编辑中".to_string(),
                    t.claude_accent_soft,
                    t.claude_accent,
                    t.claude_accent,
                ));
            }
            let rm_btn: Element<'_, Message> = if rm_armed {
                button(text("确认删?").size(11).color(t.error))
                    .padding([5, 8])
                    .style(theme::danger_button(mode))
                    .on_press(Message::ArmRemoveProvider((*id).clone()))
                    .into()
            } else {
                icon_tooltip(
                    button(icons::icon(icons::TRASH, 13.5, t.error))
                        .padding([6, 7])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::ArmRemoveProvider((*id).clone())),
                    "删除供应商（需二次点击确认）",
                    mode,
                )
            };
            let row_item = container(
                row![
                    text("●").size(10).color(dot_color),
                    column![
                        title_badges,
                        text(truncate_display_width(url_preview, 44))
                            .size(11.5)
                            .font(theme::mono_font())
                            .color(t.text_muted),
                    ]
                    .spacing(3)
                    .width(Length::Fill),
                    toggler(enabled)
                        .on_toggle(move |v| Message::ToggleProviderEnabled(
                            provider_id_clone.clone(),
                            v
                        ))
                        .size(20.0)
                        .style(theme::claude_toggler(mode)),
                    button(text("编辑").size(12))
                        .padding([5, 10])
                        .style(theme::subtle_chip_button(mode))
                        .on_press(Message::EditProvider((*id).clone())),
                    rm_btn,
                ]
                .spacing(10)
                .align_y(Alignment::Center)
                .width(Length::Fill),
            )
            .padding([12, 16]);

            list_col = list_col.push(row_item);
        }
    }

    content = content
        .push(section_heading(
            t,
            "已配置供应商",
            "停用供应商后，其下属模型将自动从对话模型选择器中隐藏",
        ))
        .push(
            container(list_col)
                .width(Length::Fill)
                .style(theme::settings_group_card(mode)),
        );

    // 3. Add / Edit Provider Form with Presets
    let presets: &[(&str, &str, &str, &str)] = &[
        (
            "Anthropic",
            "anthropic",
            "anthropic",
            "https://api.anthropic.com",
        ),
        ("OpenAI", "openai", "openai", "https://api.openai.com/v1"),
        (
            "DeepSeek",
            "deepseek",
            "openai",
            "https://api.deepseek.com/v1",
        ),
        (
            "Moonshot",
            "moonshot",
            "openai",
            "https://api.moonshot.cn/v1",
        ),
        (
            "Gemini",
            "google",
            "google-genai",
            "https://generativelanguage.googleapis.com",
        ),
        ("Vertex AI", "vertexai", "vertexai", ""),
    ];
    let mut preset_row = row![].spacing(6).align_y(Alignment::Center);
    for (label, id, ptype, url) in presets {
        preset_row = preset_row.push(
            button(text(*label).size(11.5))
                .padding([5, 10])
                .style(theme::subtle_chip_button(mode))
                .on_press(Message::ApplyProviderPreset {
                    id: (*id).to_string(),
                    provider_type: (*ptype).to_string(),
                    base_url: (*url).to_string(),
                }),
        );
    }

    let canon_ptype = canonical_provider_type(&app.provider_type_input);
    let selected_ptype = PROVIDER_TYPES
        .iter()
        .find(|opt| opt.value == canon_ptype)
        .cloned()
        .or_else(|| Some(PROVIDER_TYPES[0].clone()));

    let editing_existing = app.raw_config.providers.get(app.provider_id_input.trim());
    let existing_has_key = editing_existing
        .and_then(|p| p.api_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty());

    let mut key_row = row![
        text_input(
            if existing_has_key {
                "留空将保留当前已保存的 API Key，或输入新密钥覆盖"
            } else {
                "输入 API Key（如 sk-...）"
            },
            &app.provider_api_key_input,
        )
        .secure(!app.provider_show_key)
        .on_input(Message::ProviderApiKeyChanged)
        .padding([8, 12])
        .size(13)
        .style(theme::input_style(mode))
        .width(Length::Fill),
        icon_tooltip(
            button(icons::icon(
                if app.provider_show_key {
                    icons::EYE_OFF
                } else {
                    icons::EYE
                },
                14.5,
                t.text_secondary,
            ))
            .padding([8, 10])
            .style(theme::subtle_chip_button(mode))
            .on_press(Message::ToggleProviderApiKeyVisible),
            if app.provider_show_key {
                "隐藏 API Key"
            } else {
                "显示 API Key"
            },
            mode,
        ),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if existing_has_key {
        let clear_id = app.provider_id_input.trim().to_string();
        key_row = key_row.push(
            button(text("清除已存 Key").size(12))
                .padding([8, 10])
                .style(theme::danger_button(mode))
                .on_press(Message::ClearProviderApiKey(clear_id)),
        );
    }

    let mut form_col = column![
        row![
            text(if editing_existing.is_some() {
                "编辑供应商配置"
            } else {
                "添加新供应商"
            })
            .size(15)
            .color(t.text_primary),
            space::horizontal(),
            button(text("新建空白表单").size(12).color(t.text_muted))
                .padding([4, 8])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::ResetProviderForm),
        ]
        .align_y(Alignment::Center),
        row![
            text("快捷预设").size(11.5).color(t.text_muted),
            scrollable(preset_row).direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::new().width(0).scroller_width(0),
            )),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![
            labeled_field(
                t,
                "供应商 ID (唯一标识)",
                text_input(
                    "例如 anthropic / deepseek / my-proxy",
                    &app.provider_id_input
                )
                .on_input(Message::ProviderIdChanged)
                .padding([8, 12])
                .size(13)
                .style(theme::input_style(mode))
                .into(),
            ),
            labeled_field(
                t,
                "API 协议格式",
                pick_list(PROVIDER_TYPES, selected_ptype, |opt| {
                    Message::ProviderTypeChanged(opt.value.to_string())
                })
                .text_size(13)
                .padding([8, 12])
                .width(Length::Fill)
                .style(theme::form_pick_list_style(mode))
                .menu_style(theme::pick_list_menu_style(mode))
                .into(),
            ),
        ]
        .spacing(12)
        .width(Length::Fill),
        text(provider_endpoint_hint(&app.provider_type_input))
            .size(11.5)
            .color(t.text_muted),
        labeled_field(
            t,
            "Base URL (留空使用官方默认地址)",
            text_input("https://api.example.com/v1", &app.provider_base_url_input)
                .on_input(Message::ProviderBaseUrlChanged)
                .padding([8, 12])
                .size(13)
                .style(theme::input_style(mode))
                .into(),
        ),
        labeled_field(t, "API Key", key_row.into()),
        labeled_field(
            t,
            "自定义推理字段名 reasoning_key (可选)",
            text_input(
                "留空自动识别；兼容网关可填 reasoning_content / reasoning",
                &app.provider_reasoning_key_input,
            )
            .on_input(Message::ProviderReasoningKeyChanged)
            .padding([8, 12])
            .size(13)
            .style(theme::input_style(mode))
            .into(),
        ),
    ]
    .spacing(12)
    .width(Length::Fill);

    if app
        .provider_type_input
        .trim()
        .eq_ignore_ascii_case("vertexai")
    {
        form_col = form_col.push(
            container(
                column![
                    text("Google Cloud Vertex AI 专属配置")
                        .size(12.5)
                        .color(t.claude_accent),
                    row![
                        labeled_field(
                            t,
                            "GCP Project ID",
                            text_input("my-gcp-project", &app.provider_vertex_project_input)
                                .on_input(Message::ProviderVertexProjectChanged)
                                .padding([8, 12])
                                .size(13)
                                .style(theme::input_style(mode))
                                .into(),
                        ),
                        labeled_field(
                            t,
                            "Location / Region",
                            text_input("us-central1", &app.provider_vertex_location_input)
                                .on_input(Message::ProviderVertexLocationChanged)
                                .padding([8, 12])
                                .size(13)
                                .style(theme::input_style(mode))
                                .into(),
                        ),
                    ]
                    .spacing(12),
                    labeled_field(
                        t,
                        "服务账号 Credentials JSON 路径",
                        text_input(
                            "C:\\path\\to\\service-account.json",
                            &app.provider_vertex_creds_input,
                        )
                        .on_input(Message::ProviderVertexCredsChanged)
                        .padding([8, 12])
                        .size(13)
                        .style(theme::input_style(mode))
                        .into(),
                    ),
                ]
                .spacing(10),
            )
            .width(Length::Fill)
            .padding(14)
            .style(theme::quiet_card(mode, 10.0)),
        );
    }

    form_col = form_col.push(
        row![
            button(text("保存供应商").size(13))
                .padding([8, 20])
                .style(theme::terracotta_button(mode))
                .on_press(Message::SaveProvider),
            space::horizontal(),
        ]
        .padding([4, 0]),
    );

    content = content.push(
        container(form_col)
            .width(Length::Fill)
            .padding(18)
            .style(theme::settings_group_card(mode)),
    );

    content.into()
}

// ── Section 3: Models Catalog & Capabilities ────────────────────────────────

fn view_models(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let q = app.model_search_query.trim().to_ascii_lowercase();
    let default_alias = app.raw_config.default_model.as_deref().unwrap_or("");
    let mut keys: Vec<&String> = app.raw_config.models.keys().collect();
    keys.sort_by(|a, b| {
        let ad = a.as_str() == default_alias;
        let bd = b.as_str() == default_alias;
        bd.cmp(&ad).then_with(|| a.cmp(b))
    });
    let filtered: Vec<&String> = keys
        .into_iter()
        .filter(|alias| {
            if q.is_empty() {
                return true;
            }
            let m = &app.raw_config.models[*alias];
            alias.to_ascii_lowercase().contains(&q)
                || m.provider.to_ascii_lowercase().contains(&q)
                || m.model.to_ascii_lowercase().contains(&q)
                || m.display_name
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains(&q)
        })
        .collect();

    let mut model_search_row = row![
        icons::icon(icons::SEARCH, 13.5, t.text_muted),
        text_input(
            "筛选模型别名、展示名、真实 ID 或供应商...",
            &app.model_search_query
        )
        .on_input(Message::ModelSearchChanged)
        .padding([6, 4])
        .size(12.5)
        .style(theme::borderless_input_style(mode))
        .width(Length::Fill),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if !app.model_search_query.is_empty() {
        model_search_row = model_search_row.push(
            button(icons::icon(icons::CLOSE_X, 12.0, t.text_muted))
                .padding([2, 4])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::ModelSearchChanged(String::new())),
        );
    }

    let search_bar = row![
        container(model_search_row)
            .width(Length::Fill)
            .padding([2, 12])
            .style(theme::search_pill_box(mode)),
        text(format!(
            "{} / {} 模型",
            filtered.len(),
            app.raw_config.models.len()
        ))
        .size(11.5)
        .font(theme::mono_font())
        .color(t.text_muted),
    ]
    .spacing(12)
    .align_y(Alignment::Center);

    let mut list_col = column![].width(Length::Fill);
    if filtered.is_empty() {
        list_col = list_col.push(
            container(
                text(if app.raw_config.models.is_empty() {
                    "尚未配置任何模型别名，请在下方添加。"
                } else {
                    "没有符合筛选条件的模型。"
                })
                .size(12.5)
                .color(t.text_muted),
            )
            .padding([20, 16]),
        );
    } else {
        for (i, alias) in filtered.iter().enumerate() {
            if i > 0 {
                list_col = list_col.push(rule::horizontal(1).style(theme::subtle_rule(mode)));
            }
            let Some(m) = app.raw_config.models.get(*alias) else {
                continue;
            };
            let is_def = *alias == default_alias;
            let is_editing = app.model_alias_input.trim() == alias.as_str();
            let provider_active = app
                .raw_config
                .providers
                .get(&m.provider)
                .is_some_and(|p| p.enabled != Some(false));
            let disp_title = m
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(alias.as_str());
            let mut badges = row![status_pill(
                m.provider.clone(),
                t.accent_soft,
                t.text_secondary,
                t.border,
            ),]
            .spacing(5)
            .align_y(Alignment::Center);

            if !provider_active {
                badges = badges.push(status_pill(
                    "供应商已停用".to_string(),
                    t.warning_soft,
                    t.warning,
                    t.warning,
                ));
            }
            if let Some(ctx) = m.max_context_size {
                badges = badges.push(status_pill(
                    format!("{}k ctx", ctx / 1000),
                    t.bg_code,
                    t.text_muted,
                    t.border,
                ));
            }
            if let Some(out) = m.max_output_size {
                badges = badges.push(status_pill(
                    format!("{}k out", (out / 1000).max(1)),
                    t.bg_code,
                    t.text_muted,
                    t.border,
                ));
            }
            if m.capabilities.as_ref().and_then(|c| c.thinking) == Some(true) {
                badges = badges.push(status_pill(
                    "思考".to_string(),
                    t.claude_accent_soft,
                    t.claude_accent,
                    t.claude_accent,
                ));
            }
            if m.capabilities.as_ref().and_then(|c| c.image_in) == Some(true) {
                badges = badges.push(status_pill(
                    "视觉".to_string(),
                    t.success_soft,
                    t.success,
                    t.success,
                ));
            }
            if m.capabilities.as_ref().and_then(|c| c.video_in) == Some(true) {
                badges = badges.push(status_pill(
                    "视频".to_string(),
                    t.warning_soft,
                    t.warning,
                    t.warning,
                ));
            }

            let mut title_row = row![
                text(truncate_display_width(disp_title, 28))
                    .size(13.5)
                    .color(if provider_active {
                        t.text_primary
                    } else {
                        t.text_muted
                    }),
            ]
            .spacing(6)
            .align_y(Alignment::Center);
            if disp_title != alias.as_str() {
                title_row = title_row.push(
                    text(format!("({})", truncate_display_width(alias, 18)))
                        .size(11.5)
                        .font(theme::mono_font())
                        .color(t.text_muted),
                );
            }
            if is_def {
                title_row = title_row.push(status_pill(
                    "默认".to_string(),
                    t.claude_accent_soft,
                    t.claude_accent,
                    t.claude_accent,
                ));
            }
            if is_editing {
                title_row = title_row.push(status_pill(
                    "编辑中".to_string(),
                    t.accent_soft,
                    t.text_primary,
                    t.border_strong,
                ));
            }

            let mut item_row = row![
                icons::icon(
                    icons::STAR,
                    14.0,
                    if is_def {
                        t.claude_accent
                    } else {
                        t.border_strong
                    },
                ),
                column![
                    title_row,
                    text(truncate_display_width(&m.model, 28))
                        .size(11.5)
                        .font(theme::mono_font())
                        .color(t.text_muted),
                    badges,
                ]
                .spacing(4)
                .width(Length::Fill),
            ]
            .spacing(10)
            .align_y(Alignment::Center)
            .width(Length::Fill);

            if !is_def {
                item_row = item_row.push(
                    button(text("设为默认").size(11.5))
                        .padding([5, 9])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::SetDefaultModelConfig((*alias).clone())),
                );
            }
            let rm_armed = app.is_confirm_armed(&format!("rm-model:{alias}"));
            let rm_btn: Element<'_, Message> = if rm_armed {
                button(text("确认删?").size(11).color(t.error))
                    .padding([5, 8])
                    .style(theme::danger_button(mode))
                    .on_press(Message::ArmRemoveModel((*alias).clone()))
                    .into()
            } else {
                icon_tooltip(
                    button(icons::icon(icons::TRASH, 13.5, t.error))
                        .padding([6, 7])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::ArmRemoveModel((*alias).clone())),
                    "删除模型（需二次点击确认）",
                    mode,
                )
            };
            item_row = item_row
                .push(
                    button(text("编辑").size(12))
                        .padding([5, 10])
                        .style(theme::subtle_chip_button(mode))
                        .on_press(Message::EditModel((*alias).clone())),
                )
                .push(rm_btn);

            list_col = list_col.push(container(item_row).padding([11, 16]));
        }
    }

    // Add / Edit Model Form
    let mut provider_ids: Vec<String> = app.raw_config.providers.keys().cloned().collect();
    provider_ids.sort();
    let provider_field: Element<'_, Message> = if provider_ids.is_empty() {
        text_input("请先在「模型供应商」添加供应商", &app.model_provider_input)
            .on_input(Message::ModelProviderChanged)
            .padding([8, 12])
            .size(13)
            .style(theme::input_style(mode))
            .into()
    } else {
        let selected = provider_ids
            .iter()
            .find(|p| *p == &app.model_provider_input)
            .cloned();
        pick_list(provider_ids, selected, Message::ModelProviderChanged)
            .placeholder("选择所属供应商...")
            .text_size(13)
            .padding([8, 12])
            .width(Length::Fill)
            .style(theme::form_pick_list_style(mode))
            .menu_style(theme::pick_list_menu_style(mode))
            .into()
    };

    let caps_row = row![
        checkbox(app.model_cap_thinking)
            .label("推理思考 (thinking)")
            .on_toggle(Message::ModelCapThinkingToggled)
            .size(16.0)
            .text_size(12.5)
            .style(theme::claude_checkbox(mode)),
        checkbox(app.model_cap_image_in)
            .label("图片理解 (image_in)")
            .on_toggle(Message::ModelCapImageToggled)
            .size(16.0)
            .text_size(12.5)
            .style(theme::claude_checkbox(mode)),
        checkbox(app.model_cap_video_in)
            .label("视频理解 (video_in)")
            .on_toggle(Message::ModelCapVideoToggled)
            .size(16.0)
            .text_size(12.5)
            .style(theme::claude_checkbox(mode)),
    ]
    .spacing(20)
    .align_y(Alignment::Center);

    let form = container(
        column![
            row![
                text(
                    if app
                        .raw_config
                        .models
                        .contains_key(app.model_alias_input.trim())
                    {
                        "编辑模型配置"
                    } else {
                        "添加新模型"
                    }
                )
                .size(15)
                .color(t.text_primary),
                space::horizontal(),
                button(text("清空表单").size(12).color(t.text_muted))
                    .padding([4, 8])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::ResetModelForm),
            ]
            .align_y(Alignment::Center),
            row![
                labeled_field(
                    t,
                    "模型别名 (alias)",
                    text_input("例如 claude-sonnet-4", &app.model_alias_input)
                        .on_input(Message::ModelAliasChanged)
                        .padding([8, 12])
                        .size(13)
                        .style(theme::input_style(mode))
                        .into(),
                ),
                labeled_field(
                    t,
                    "展示名称 (可选)",
                    text_input("例如 Claude Sonnet 4", &app.model_display_name_input)
                        .on_input(Message::ModelDisplayNameChanged)
                        .padding([8, 12])
                        .size(13)
                        .style(theme::input_style(mode))
                        .into(),
                ),
            ]
            .spacing(12),
            row![
                labeled_field(t, "所属供应商", provider_field),
                labeled_field(
                    t,
                    "真实模型 ID (wire model)",
                    text_input("例如 claude-sonnet-4-20250514", &app.model_wire_name_input)
                        .on_input(Message::ModelWireNameChanged)
                        .padding([8, 12])
                        .size(13)
                        .style(theme::input_style(mode))
                        .into(),
                ),
            ]
            .spacing(12),
            row![
                labeled_field(
                    t,
                    "上下文窗口 (max_context_size)",
                    text_input("128000", &app.model_context_input)
                        .on_input(Message::ModelContextChanged)
                        .padding([8, 12])
                        .size(13)
                        .style(theme::input_style(mode))
                        .into(),
                ),
                labeled_field(
                    t,
                    "最大输出 Token (max_output_size，可选)",
                    text_input("例如 16384", &app.model_max_output_input)
                        .on_input(Message::ModelMaxOutputChanged)
                        .padding([8, 12])
                        .size(13)
                        .style(theme::input_style(mode))
                        .into(),
                ),
            ]
            .spacing(12),
            labeled_field(
                t,
                "模型级 reasoning_key 覆盖 (可选)",
                text_input("留空继承供应商设置", &app.model_reasoning_key_input)
                    .on_input(Message::ModelReasoningKeyChanged)
                    .padding([8, 12])
                    .size(13)
                    .style(theme::input_style(mode))
                    .into(),
            ),
            column![
                text("声明能力 (Capabilities)")
                    .size(12)
                    .color(t.text_secondary),
                caps_row,
            ]
            .spacing(8),
            row![
                button(text("保存模型").size(13))
                    .padding([8, 20])
                    .style(theme::terracotta_button(mode))
                    .on_press(Message::SaveModel),
                space::horizontal(),
            ]
            .padding([4, 0]),
        ]
        .spacing(12),
    )
    .width(Length::Fill)
    .padding(18)
    .style(theme::settings_group_card(mode));

    let list_card = container(list_col)
        .width(Length::Fill)
        .style(theme::settings_group_card(mode));

    column![search_bar, list_card, form,]
        .spacing(16)
        .width(Length::Fill)
        .into()
}

// ── Section 4: Safety, Sandbox & Permission Rules ───────────────────────────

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

    let perm_cards = column![
        radio_option_card(
            mode,
            "手动确认 (Manual · 推荐)",
            "执行 Shell 命令、修改文件或调用敏感工具前均弹窗请求你的确认",
            cur_perm == PermissionMode::Manual,
            Message::SetDefaultPermissionConfig(PermissionMode::Manual),
        ),
        radio_option_card(
            mode,
            "智能自动 (Auto)",
            "常规只读与工作区内安全操作自动放行，高危或越界命令仍会请求确认",
            cur_perm == PermissionMode::Auto,
            Message::SetDefaultPermissionConfig(PermissionMode::Auto),
        ),
        radio_option_card(
            mode,
            "全自动免确认 (Yolo)",
            "除下方显式拒绝规则与文件沙箱硬边界外，自动批准全部工具调用",
            cur_perm == PermissionMode::Yolo,
            Message::SetDefaultPermissionConfig(PermissionMode::Yolo),
        ),
    ]
    .spacing(8);

    let sandbox_cards = column![
        radio_option_card(
            mode,
            "仅只读 (ReadOnly)",
            "禁止一切文件写入，适合代码审计与方案评估",
            cur_sandbox == FileSandboxMode::ReadOnly,
            Message::SetDefaultSandboxConfig(FileSandboxMode::ReadOnly),
        ),
        radio_option_card(
            mode,
            "工作区可写 (WorkspaceWrite · 推荐)",
            "允许读写当前打开的项目目录，阻断对项目目录外任意路径的写入（Yolo 也不可绕过）",
            cur_sandbox == FileSandboxMode::WorkspaceWrite,
            Message::SetDefaultSandboxConfig(FileSandboxMode::WorkspaceWrite),
        ),
        radio_option_card(
            mode,
            "完全访问 (FullAccess)",
            "允许读写本机文件系统中的任意路径，仅建议受信任的自动化任务开启",
            cur_sandbox == FileSandboxMode::FullAccess,
            Message::SetDefaultSandboxConfig(FileSandboxMode::FullAccess),
        ),
    ]
    .spacing(8);

    // Fine-grained [[permission.rules]]
    let rules = app
        .raw_config
        .permission
        .as_ref()
        .map(|p| p.rules.as_slice())
        .unwrap_or(&[]);

    let mut rules_list = column![].width(Length::Fill);
    if rules.is_empty() {
        rules_list = rules_list.push(
            container(
                text("尚未配置自定义权限规则。可添加如 Bash(rm -rf *) 的显式拒绝规则，或 Write(src/**) 的自动放行规则。")
                    .size(12)
                    .color(t.text_muted),
            )
            .padding([16, 16]),
        );
    } else {
        for (idx, r) in rules.iter().enumerate() {
            if idx > 0 {
                rules_list = rules_list.push(rule::horizontal(1).style(theme::subtle_rule(mode)));
            }
            let (badge, bg, fg) = match r.decision {
                RuleDecision::Deny => ("DENY", t.error_soft, t.error),
                RuleDecision::Allow => ("ALLOW", t.success_soft, t.success),
                RuleDecision::Ask => ("ASK", t.warning_soft, t.warning),
            };
            rules_list = rules_list.push(
                container(
                    row![
                        status_pill(badge.to_string(), bg, fg, fg),
                        column![
                            text(r.pattern.as_str())
                                .size(12.5)
                                .font(theme::mono_font())
                                .color(t.text_primary),
                            if let Some(reason) = &r.reason {
                                text(reason.as_str()).size(11.5).color(t.text_muted)
                            } else {
                                text("用户自定义规则").size(11).color(t.text_muted)
                            },
                        ]
                        .spacing(2)
                        .width(Length::Fill),
                        button(icons::icon(icons::TRASH, 13.5, t.error))
                            .padding([5, 7])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::RemovePermissionRule(idx)),
                    ]
                    .spacing(10)
                    .align_y(Alignment::Center)
                    .width(Length::Fill),
                )
                .padding([10, 16]),
            );
        }
    }

    let add_rule_form = container(
        column![
            text("新增权限规则").size(13.5).color(t.text_primary),
            row![
                pick_list(
                    DecisionOption::ALL.as_slice(),
                    Some(DecisionOption(app.perm_rule_decision)),
                    |opt| Message::PermRuleDecisionChanged(opt.0),
                )
                .text_size(12.5)
                .padding([8, 10])
                .width(Length::Fixed(132.0))
                .style(theme::form_pick_list_style(mode))
                .menu_style(theme::pick_list_menu_style(mode)),
                text_input(
                    "匹配模式，如 Bash(rm -rf *) 或 Read(.env*)",
                    &app.perm_rule_pattern_input
                )
                .on_input(Message::PermRulePatternChanged)
                .on_submit(Message::AddPermissionRule)
                .padding([8, 12])
                .size(12.5)
                .font(theme::mono_font())
                .style(theme::input_style(mode))
                .width(Length::Fill),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            row![
                text_input(
                    "规则说明（可选，如：禁止危险删除命令）",
                    &app.perm_rule_reason_input
                )
                .on_input(Message::PermRuleReasonChanged)
                .on_submit(Message::AddPermissionRule)
                .padding([8, 12])
                .size(12.5)
                .style(theme::input_style(mode))
                .width(Length::Fill),
                button(text("添加规则").size(12.5))
                    .padding([8, 16])
                    .style(theme::terracotta_button(mode))
                    .on_press(Message::AddPermissionRule),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(10),
    )
    .width(Length::Fill)
    .padding(16)
    .style(theme::settings_group_card(mode));

    column![
        section_heading(t, "执行权限模式", "决定 Agent 在工具调用前的默认授权策略"),
        perm_cards,
        section_heading(
            t,
            "文件沙箱硬边界",
            "独立于权限模式生效，即使 Yolo 也无法突破此边界"
        ),
        sandbox_cards,
        section_heading(
            t,
            "细粒度权限规则 ([[permission.rules]])",
            "按工具与参数模式精准配置允许、询问或永久拒绝策略",
        ),
        container(rules_list)
            .width(Length::Fill)
            .style(theme::settings_group_card(mode)),
        add_rule_form,
    ]
    .spacing(16)
    .width(Length::Fill)
    .into()
}

// ── Section 5: Computer Use ([computer_use]) ────────────────────────────────

fn view_computer_use(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let cu = app.raw_config.computer_use.as_ref();
    let cu_enabled = cu.is_some_and(|c| c.enabled);
    let cu_mode = cu
        .and_then(|c| c.permission_mode)
        .unwrap_or(ComputerUsePermissionMode::Standard);

    let master_card = container(
        column![
            setting_row(
                mode,
                "启用电脑操作 (Computer Use)",
                "在 Agent 会话中启用桌面操作协议注入并保存驱动配置（需配合 MCP 桌面驱动或 agent-desktop 技能执行实际 GUI 操作）",
                toggler(cu_enabled)
                    .on_toggle(Message::ToggleComputerUse)
                    .size(22.0)
                    .style(theme::claude_toggler(mode))
                    .into(),
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            container(
                row![
                    column![
                        text("本机桌面驱动状态").size(13).color(t.text_primary),
                        text(app.cu_driver_status.as_deref().unwrap_or(
                            "点击右侧按钮检测系统 PATH 与本地目录中的 cua / agent-desktop 驱动"
                        ),)
                        .size(11.5)
                        .color(match app.cu_driver_status.as_deref() {
                            Some(s) if s.contains("已检测") || s.contains("已就绪") =>
                                t.success,
                            Some(s)
                                if s.contains("未检测")
                                    || s.contains("未在")
                                    || s.contains("异常") =>
                            {
                                t.warning
                            }
                            _ => t.text_muted,
                        }),
                    ]
                    .spacing(3)
                    .width(Length::Fill),
                    button(text("检测本机驱动").size(12))
                        .padding([6, 12])
                        .style(theme::subtle_chip_button(mode))
                        .on_press(Message::ProbeComputerUseDriver),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            )
            .padding([12, 16]),
        ]
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .style(theme::settings_group_card(mode));

    let mode_cards = column![
        radio_option_card(
            mode,
            "标准模式 (Standard · 推荐)",
            "每次执行敏感桌面点击、文本提交或窗口操作前均弹窗确认",
            cu_enabled && cu_mode == ComputerUsePermissionMode::Standard,
            Message::SetComputerUseMode(ComputerUsePermissionMode::Standard),
        ),
        radio_option_card(
            mode,
            "边界模式 (Bounded)",
            "限定在当前目标应用窗口内自动交互，跨应用或系统级敏感操作仍需确认",
            cu_enabled && cu_mode == ComputerUsePermissionMode::Bounded,
            Message::SetComputerUseMode(ComputerUsePermissionMode::Bounded),
        ),
        radio_option_card(
            mode,
            "无限制模式 (Unrestricted)",
            "允许全桌面免确认操控，适合完全无人值守的受信任环境",
            cu_enabled && cu_mode == ComputerUsePermissionMode::Unrestricted,
            Message::SetComputerUseMode(ComputerUsePermissionMode::Unrestricted),
        ),
    ]
    .spacing(8);

    let driver_form = container(
        column![
            text("自定义驱动命令与启动参数 (可选)")
                .size(14)
                .color(t.text_primary),
            row![
                labeled_field(
                    t,
                    "可执行命令 (command)",
                    text_input("例如 cua 或 agent-desktop", &app.cu_command_input)
                        .on_input(Message::CuCommandChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
                labeled_field(
                    t,
                    "附加参数 (args，空格分隔)",
                    text_input("例如 --headless", &app.cu_args_input)
                        .on_input(Message::CuArgsChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
            ]
            .spacing(12),
            row![
                button(text("保存驱动配置").size(13))
                    .padding([8, 18])
                    .style(theme::terracotta_button(mode))
                    .on_press(Message::SaveComputerUseCommand),
                space::horizontal(),
            ],
        ]
        .spacing(12),
    )
    .width(Length::Fill)
    .padding(18)
    .style(theme::settings_group_card(mode));

    let mode_heading_row = row![
        section_heading(
            t,
            "操作授权策略",
            if cu_enabled {
                "控制 Agent 操控本机桌面 GUI 时的安全边界"
            } else {
                "当前已停用；可预先选择授权策略，开启上方总开关后生效"
            },
        ),
        space::horizontal(),
        status_pill(
            if cu_enabled {
                "已启用".to_string()
            } else {
                format!("当前已停用 · 预设 {:?}", cu_mode)
            },
            if cu_enabled {
                t.success_soft
            } else {
                t.accent_soft
            },
            if cu_enabled { t.success } else { t.text_muted },
            if cu_enabled { t.success } else { t.border },
        ),
    ]
    .align_y(Alignment::Center);

    column![master_card, mode_heading_row, mode_cards, driver_form,]
        .spacing(16)
        .width(Length::Fill)
        .into()
}

// ── Section 6: Loop & Context Control ([loop_control]) ──────────────────────

fn view_loop_control(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let form = container(
        column![
            row![
                labeled_field(
                    t,
                    "单轮最大步数 (1~500)",
                    text_input("50", &app.loop_max_steps_input)
                        .on_input(Message::LoopMaxStepsChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
                labeled_field(
                    t,
                    "单步最大重试 (1~20)",
                    text_input("3", &app.loop_max_retries_input)
                        .on_input(Message::LoopMaxRetriesChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
            ]
            .spacing(14),
            row![
                labeled_field(
                    t,
                    "自动压缩阈值 (0.10~0.99)",
                    text_input("0.85", &app.loop_compaction_ratio_input)
                        .on_input(Message::LoopCompactionRatioChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
                labeled_field(
                    t,
                    "预留上下文 (Token)",
                    text_input("16000", &app.loop_reserved_ctx_input)
                        .on_input(Message::LoopReservedCtxChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
            ]
            .spacing(14),
            row![
                labeled_field(
                    t,
                    "首 Token 超时 (ms)",
                    text_input("30000", &app.loop_first_token_ms_input)
                        .on_input(Message::LoopFirstTokenMsChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
                labeled_field(
                    t,
                    "流式空闲超时 (ms)",
                    text_input("60000", &app.loop_idle_ms_input)
                        .on_input(Message::LoopIdleMsChanged)
                        .padding([8, 12])
                        .size(13)
                        .font(theme::mono_font())
                        .style(theme::input_style(mode))
                        .into(),
                ),
            ]
            .spacing(14),
            labeled_field(
                t,
                "写后审查最大次数 (0~20)",
                text_input("3", &app.loop_post_write_reviews_input)
                    .on_input(Message::LoopPostWriteReviewsChanged)
                    .padding([8, 12])
                    .size(13)
                    .font(theme::mono_font())
                    .style(theme::input_style(mode))
                    .into(),
            ),
            row![
                button(text("保存循环与上下文参数").size(13))
                    .padding([8, 20])
                    .style(theme::terracotta_button(mode))
                    .on_press(Message::SaveLoopControl),
                button(
                    row![
                        icons::icon(icons::ROTATE_CCW, 13.0, t.text_secondary),
                        text("填充推荐默认值").size(12.5).color(t.text_secondary),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([8, 14])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::ResetLoopControlDefaults),
                space::horizontal(),
            ]
            .spacing(10)
            .padding([6, 0]),
        ]
        .spacing(14),
    )
    .width(Length::Fill)
    .padding(20)
    .style(theme::settings_group_card(mode));

    column![
        section_heading(
            t,
            "执行循环与上下文窗口调优",
            "控制 Agent 自主多步执行上限、上下文自动压缩时机及流式网络容错超时",
        ),
        form,
    ]
    .spacing(14)
    .width(Length::Fill)
    .into()
}

// ── Section 11: Raw config.toml Full-Height Editor ──────────────────────────

fn view_raw_config(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let cfg_path = default_config_path();
    let is_dirty = app.raw_config_editor.text() != app.raw_config_saved_text;

    let mut top_row = row![
        icons::icon(icons::FILE_CODE, 14.5, t.text_muted),
        text(truncate_display_width(&cfg_path.display().to_string(), 42))
            .size(12)
            .font(theme::mono_font())
            .color(t.text_secondary)
            .width(Length::Fill),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    if is_dirty {
        top_row = top_row.push(status_pill(
            "有未保存修改 · Ctrl+S 保存".to_string(),
            t.warning_soft,
            t.warning,
            t.warning,
        ));
    }

    top_row = top_row
        .push(
            button(text("在资源管理器显示").size(12))
                .padding([6, 10])
                .style(theme::ghost_button(mode, false))
                .on_press(Message::RevealInExplorer(cfg_path)),
        )
        .push(
            button(text("从磁盘重载").size(12))
                .padding([6, 12])
                .style(theme::subtle_chip_button(mode))
                .on_press(Message::ReloadSettings),
        )
        .push(
            button(text("校验并保存").size(12.5))
                .padding([6, 16])
                .style(theme::terracotta_button(mode))
                .on_press(Message::SaveRawConfig),
        );

    let mut col = column![top_row]
        .spacing(10)
        .width(Length::Fill)
        .height(Length::Fill);

    if let Some(err) = &app.raw_config_save_error {
        col = col.push(
            container(text(err.as_str()).size(12).color(t.error))
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::badge_style(
                    t.error_soft,
                    t.error,
                    Color { a: 0.35, ..t.error },
                )),
        );
    }

    col.push(
        text_editor(&app.raw_config_editor)
            .on_action(Message::RawConfigAction)
            .font(theme::mono_font())
            .height(Length::Fill)
            .padding(14)
            .size(12.5)
            .style(theme::editor_style(mode)),
    )
    .into()
}

// ── Section 12: About, Maintenance & Auto-Updater ───────────────────────────

fn view_updates(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let has_session = !app.snapshot.session_id.is_empty();

    let hero =
        container(
            row![
                container(icons::icon(icons::LOGO_MARK, 28.0, t.claude_accent))
                    .padding(12)
                    .style(theme::badge_style(
                        t.claude_accent_soft,
                        t.claude_accent,
                        Color::TRANSPARENT,
                    )),
                column![
                row![
                    text("LMCODE Desktop").size(17).color(t.text_primary),
                    status_pill(
                        format!("v{CURRENT_VERSION}"),
                        t.claude_accent_soft,
                        t.claude_accent,
                        t.claude_accent,
                    ),
                    status_pill(
                        "Rust Native GPU".to_string(),
                        t.accent_soft,
                        t.text_secondary,
                        t.border,
                    ),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text("零 Electron · 零 WebView2，基于 iced GPU 渲染与进程内 lmcode-core 引擎构建。")
                    .size(12.5)
                    .color(t.text_secondary),
            ]
                .spacing(5)
                .width(Length::Fill),
                button(
                    row![
                        icons::icon(icons::EXTERNAL_LINK, 13.0, t.text_primary),
                        text("GitHub").size(12.5).color(t.text_primary),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .padding([7, 12])
                .style(theme::subtle_chip_button(mode))
                .on_press(Message::OpenUrl(
                    "https://github.com/Lyin01/LMcode-desktop".to_string(),
                )),
            ]
            .spacing(14)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding(18)
        .style(theme::settings_group_card(mode));

    let maintenance = container(
        column![
            setting_row(
                mode,
                "压缩当前会话上下文 (/compact)",
                if has_session {
                    "总结历史消息并释放上下文窗口，保留核心记忆与上下文连续性"
                } else {
                    "请先进入一个已有对话后再执行压缩"
                },
                button(text("立即压缩").size(12.5))
                    .padding([6, 14])
                    .style(theme::subtle_chip_button(mode))
                    .on_press_maybe(
                        (has_session && !app.turn_running).then_some(Message::CompactSession)
                    )
                    .into(),
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            setting_row(
                mode,
                "导出当前会话为 ZIP 归档",
                "打包完整转录本与元数据用于备份或问题排查",
                button(text("导出 ZIP").size(12.5))
                    .padding([6, 14])
                    .style(theme::subtle_chip_button(mode))
                    .on_press_maybe(has_session.then_some(Message::ExportSessionDialog))
                    .into(),
            ),
            rule::horizontal(1).style(theme::subtle_rule(mode)),
            setting_row(
                mode,
                "本地配置与数据目录",
                "打开 ~/.lmcode（或桌面用户数据目录）检查 config.toml、记忆库与日志",
                button(text("打开目录").size(12.5))
                    .padding([6, 14])
                    .style(theme::subtle_chip_button(mode))
                    .on_press(Message::OpenConfigDir)
                    .into(),
            ),
        ]
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .style(theme::settings_group_card(mode));

    let update_busy = matches!(
        app.update_status,
        UpdateStatus::Checking | UpdateStatus::Downloading { .. }
    );
    let mut update_col = column![
        row![
            column![
                text("自动更新 (GitHub Releases)")
                    .size(14.5)
                    .color(t.text_primary),
                text("安装包下载后自动执行 SHA-256 完整性校验")
                    .size(12)
                    .color(t.text_muted),
            ]
            .spacing(2),
            space::horizontal(),
            button(
                row![
                    icons::icon(
                        icons::REFRESH_CW,
                        13.0,
                        if update_busy {
                            t.text_muted
                        } else {
                            t.text_primary
                        },
                    ),
                    text(if matches!(app.update_status, UpdateStatus::Checking) {
                        "检查中…"
                    } else {
                        "检查更新"
                    })
                    .size(12.5)
                    .color(if update_busy {
                        t.text_muted
                    } else {
                        t.text_primary
                    }),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            )
            .padding([7, 14])
            .style(theme::subtle_chip_button(mode))
            .on_press_maybe((!update_busy).then_some(Message::CheckUpdates)),
        ]
        .align_y(Alignment::Center),
    ]
    .spacing(12);

    match &app.update_status {
        UpdateStatus::Idle => {
            update_col = update_col.push(
                text("尚未检查更新，点击右侧按钮立即检测最新版 Release。")
                    .size(12.5)
                    .color(t.text_muted),
            );
        }
        UpdateStatus::Checking => {
            update_col = update_col.push(status_pill(
                "正在连接 GitHub Releases 检查更新…".to_string(),
                t.warning_soft,
                t.warning,
                t.warning,
            ));
        }
        UpdateStatus::UpToDate => {
            update_col = update_col.push(status_pill(
                format!("当前 v{CURRENT_VERSION} 已是最新版本"),
                t.success_soft,
                t.success,
                t.success,
            ));
        }
        UpdateStatus::Available(info) => {
            update_col = update_col
                .push(status_pill(
                    format!("发现新版本 v{}", info.version),
                    t.claude_accent_soft,
                    t.claude_accent,
                    t.claude_accent,
                ))
                .push(
                    container(
                        scrollable(text(info.notes.as_str()).size(12).color(t.text_secondary))
                            .height(Length::Shrink)
                            .style(theme::subtle_scrollable(mode)),
                    )
                    .width(Length::Fill)
                    .max_height(200.0)
                    .padding(12)
                    .style(theme::code_box(mode)),
                )
                .push(
                    row![
                        button(text("下载并校验安装包").size(13))
                            .padding([8, 18])
                            .style(theme::terracotta_button(mode))
                            .on_press(Message::DownloadUpdate),
                        button(text("查看 Release 页面").size(12.5))
                            .padding([8, 14])
                            .style(theme::ghost_button(mode, false))
                            .on_press(Message::OpenUrl(info.html_url.clone())),
                    ]
                    .spacing(10),
                );
        }
        UpdateStatus::Downloading { version } => {
            update_col = update_col.push(status_pill(
                format!("正在下载 v{version} 并执行 SHA-256 校验…"),
                t.warning_soft,
                t.warning,
                t.warning,
            ));
        }
        UpdateStatus::ReadyToInstall { version, .. } => {
            update_col = update_col
                .push(status_pill(
                    format!("v{version} 已校验就绪"),
                    t.success_soft,
                    t.success,
                    t.success,
                ))
                .push(
                    button(text("立即启动安装向导并退出").size(13))
                        .padding([8, 18])
                        .style(theme::terracotta_button(mode))
                        .on_press(Message::InstallUpdate),
                );
        }
        UpdateStatus::Error(err) => {
            update_col = update_col.push(text(err.as_str()).size(12.5).color(t.error));
        }
    }

    column![
        hero,
        section_heading(
            t,
            "会话维护与本地数据",
            "便捷压缩上下文、导出会话或定位配置文件"
        ),
        maintenance,
        container(update_col)
            .width(Length::Fill)
            .padding(18)
            .style(theme::settings_group_card(mode)),
    ]
    .spacing(16)
    .width(Length::Fill)
    .into()
}

// ── Reusable Editorial Layout Building Blocks ───────────────────────────────

fn section_heading<'a>(
    t: theme::LmTokens,
    title: &'a str,
    subtitle: &'a str,
) -> Element<'a, Message> {
    column![
        text(title).size(14.5).color(t.text_primary),
        text(subtitle).size(12).color(t.text_muted),
    ]
    .spacing(2)
    .into()
}

fn setting_row<'a>(
    mode: ThemeMode,
    title: &'a str,
    description: &'a str,
    control: Element<'a, Message>,
) -> Element<'a, Message> {
    let t = theme::tokens(mode);
    container(
        row![
            column![
                text(title).size(13.5).color(t.text_primary),
                text(description).size(11.5).color(t.text_muted),
            ]
            .spacing(3)
            .width(Length::Fill),
            control,
        ]
        .spacing(16)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([13, 16])
    .into()
}

fn radio_option_card<'a>(
    mode: ThemeMode,
    title: &'a str,
    description: &'a str,
    selected: bool,
    on_press: Message,
) -> Element<'a, Message> {
    let t = theme::tokens(mode);
    let indicator: Element<'a, Message> = if selected {
        icons::icon(icons::CHECK, 15.0, t.claude_accent).into()
    } else {
        text("○").size(13).color(t.text_muted).into()
    };

    button(
        row![
            column![
                text(title).size(13.5).color(t.text_primary),
                text(description).size(11.5).color(t.text_muted),
            ]
            .spacing(3)
            .width(Length::Fill),
            indicator,
        ]
        .spacing(14)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .padding([12, 16])
    .style(theme::radio_card_button(mode, selected))
    .on_press(on_press)
    .into()
}

fn labeled_field<'a>(
    t: theme::LmTokens,
    label: &'a str,
    input: Element<'a, Message>,
) -> Element<'a, Message> {
    column![text(label).size(12).color(t.text_secondary), input]
        .spacing(6)
        .width(Length::Fill)
        .into()
}
