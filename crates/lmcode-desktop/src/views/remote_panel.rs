//! LAN Remote Companion panel with native GPU QR code rendering.

use iced::widget::{button, column, container, qr_code, row, scrollable, space, text, text_input};
use iced::{Alignment, Element, Length};

use crate::state::{App, Message};
use crate::theme;
use crate::views::status_pill;

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);

    let is_running = app.remote_info.is_some();

    let mut content = column![
        text("同一局域网下的手机或平板扫码即可查看实时流式输出、发送指令与审批工具调用。")
            .size(12.5)
            .color(t.text_secondary),
    ]
    .spacing(12)
    .width(Length::Fill);

    let controls = container(
        column![
            row![
                text("监听端口").size(12.5).color(t.text_secondary),
                text_input("8765", &app.remote_port_input)
                    .on_input(Message::RemotePortChanged)
                    .padding([5, 10])
                    .size(12.5)
                    .width(Length::Fixed(96.0))
                    .style(theme::input_style(mode)),
                space::horizontal(),
                if is_running {
                    status_pill("运行中".to_string(), t.success_soft, t.success, t.success)
                } else {
                    status_pill("已停止".to_string(), t.accent_soft, t.text_muted, t.border)
                },
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            row![
                if is_running {
                    button(text("停止远程服务").size(12.5))
                        .padding([6, 14])
                        .style(theme::danger_button(mode))
                        .on_press(Message::RemoteStop)
                } else if app.remote_starting {
                    button(text("启动中…").size(12.5))
                        .padding([6, 14])
                        .style(theme::secondary_button(mode))
                } else {
                    button(text("启动远程服务").size(12.5))
                        .padding([6, 14])
                        .style(theme::primary_button(mode))
                        .on_press(Message::RemoteStart)
                },
                if is_running {
                    button(text("轮换配对 Token").size(12.5))
                        .padding([6, 12])
                        .style(theme::secondary_button(mode))
                        .on_press(Message::RemoteRegenerateToken)
                } else {
                    button(text("256-bit 随机令牌保护").size(11.5))
                        .padding([6, 10])
                        .style(theme::ghost_button(mode, false))
                },
            ]
            .spacing(8),
        ]
        .spacing(10),
    )
    .width(Length::Fill)
    .padding(12)
    .style(theme::surface_card(mode, 10.0));

    content = content.push(controls);

    if let Some(info) = &app.remote_info {
        if let Some(qr_data) = &app.remote_qr {
            let qr_box = container(
                column![
                    text("手机扫码配对").size(13).color(t.text_primary),
                    container(qr_code(qr_data).cell_size(5.0).style(|_| qr_code::Style {
                        cell: iced::Color::BLACK,
                        background: iced::Color::WHITE,
                    }),)
                    .padding(12)
                    .style(theme::badge_style(
                        iced::Color::WHITE,
                        iced::Color::BLACK,
                        t.border_strong,
                    )),
                    button(text("复制配对链接").size(12))
                        .padding([6, 14])
                        .style(theme::secondary_button(mode))
                        .on_press(Message::CopyText(info.pairing_url.clone())),
                ]
                .spacing(10)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .padding(14)
            .center_x(Length::Fill)
            .style(theme::surface_card(mode, 10.0));

            content = content.push(qr_box);
        }

        let mut urls_col = column![text("可用局域网地址").size(12).color(t.text_muted),].spacing(4);
        for url in &info.lan_urls {
            urls_col = urls_col.push(
                row![
                    text(url.as_str())
                        .size(12)
                        .font(theme::mono_font())
                        .color(t.link),
                    space::horizontal(),
                    button(text("复制").size(11))
                        .padding([2, 8])
                        .style(theme::ghost_button(mode, false))
                        .on_press(Message::CopyText(url.clone())),
                ]
                .align_y(Alignment::Center),
            );
        }

        urls_col = urls_col
            .push(
                row![
                    text("当前访问令牌 (Token)").size(12).color(t.text_muted),
                    space::horizontal(),
                    button(text("复制 Token").size(11))
                        .padding([2, 8])
                        .style(theme::secondary_button(mode))
                        .on_press(Message::CopyText(info.token.clone())),
                ]
                .align_y(Alignment::Center),
            )
            .push(
                text(info.token.as_str())
                    .size(11)
                    .font(theme::mono_font())
                    .color(t.text_secondary)
                    .wrapping(text::Wrapping::Glyph),
            );

        content = content.push(
            container(urls_col)
                .width(Length::Fill)
                .padding(12)
                .style(theme::code_box(mode)),
        );
    }

    scrollable(content)
        .height(Length::Fill)
        .style(theme::subtle_scrollable(mode))
        .into()
}
