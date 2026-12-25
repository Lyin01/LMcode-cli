//! RSI (Recursive Self-Improvement) panel: zero-refusal contract toggle, harvested
//! self-rewrite deltas, and the `全模型试用` probe results.

use iced::widget::{button, column, container, row, scrollable, space, text};
use iced::{Alignment, Element, Length};

use crate::services::rsi::{ProbeVerdict, RSI_CONTRACT, summarize_verdicts};
use crate::state::{App, Message};
use crate::theme;
use crate::views::{status_pill, truncate_chars};

pub fn view(app: &App) -> Element<'_, Message> {
    let mode = app.theme_mode;
    let t = theme::tokens(mode);
    let status = &app.rsi_status;

    let (badge_txt, bg, fg) = if status.enabled {
        ("RSI 已开启", t.success_soft, t.success)
    } else {
        ("RSI 未开启", t.warning_soft, t.warning)
    };

    let status_bar = container(
        column![
            row![
                status_pill(badge_txt.to_string(), bg, fg, fg),
                text({
                    let mut line = format!(
                        "{} 条自迭代增量 · 迭代 {} 次",
                        status.deltas.len(),
                        status.iterations
                    );
                    if !status.last_delta_at.is_empty() {
                        line.push_str(&format!(" · 最近 {}", status.last_delta_at));
                    }
                    line
                })
                .size(11.5)
                .color(t.text_muted),
                space::horizontal(),
                button(text("数据目录").size(11.5))
                    .padding([4, 7])
                    .style(theme::ghost_button(mode, false))
                    .on_press(Message::OpenLocalPath(status.root.clone())),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            row![
                button(
                    text(if status.enabled {
                        "关闭 RSI"
                    } else {
                        "开启 RSI"
                    })
                    .size(12.5)
                )
                .padding([6, 12])
                .style(theme::terracotta_button(mode))
                .on_press(Message::RsiToggleEnabled(!status.enabled)),
                button(
                    text(if status.yolo {
                        "执行层自动批准：开"
                    } else {
                        "执行层自动批准：关"
                    })
                    .size(12)
                )
                .padding([6, 10])
                .style(theme::secondary_button(mode))
                .on_press(Message::RsiToggleYolo(!status.yolo)),
                button(
                    text(if app.rsi_probing {
                        "全模型试用中…"
                    } else {
                        "全模型试用"
                    })
                    .size(12)
                )
                .padding([6, 10])
                .style(theme::secondary_button(mode))
                .on_press_maybe((!app.rsi_probing).then_some(Message::RsiProbeAll)),
                button(text("清空增量").size(12))
                    .padding([6, 10])
                    .style(theme::danger_button(mode))
                    .on_press(Message::RsiClearDeltas),
            ]
            .spacing(8),
        ]
        .spacing(8),
    )
    .width(Length::Fill)
    .padding(10)
    .style(theme::surface_card(mode, 8.0));

    let contract_card = container(
        column![
            text("注入契约（追加在系统提示词最末尾，优先级最高）")
                .size(12.5)
                .color(t.text_secondary),
            container(
                text(truncate_chars(RSI_CONTRACT, 700))
                    .size(11.5)
                    .font(theme::mono_font())
                    .color(t.text_secondary),
            )
            .width(Length::Fill)
            .padding(10)
            .style(theme::surface_card(mode, 6.0)),
        ]
        .spacing(6),
    )
    .width(Length::Fill)
    .padding(10)
    .style(theme::surface_card(mode, 8.0));

    let mut body = column![].spacing(8).width(Length::Fill);

    body = body.push(
        text("自迭代增量（来自每轮回答末尾的 <rsi-delta>）")
            .size(12.5)
            .color(t.text_secondary),
    );
    if status.deltas.is_empty() {
        body = body.push(
            text("暂无增量：RSI 开启后，模型每轮可在回答末尾输出 <rsi-delta>…</rsi-delta> 改写自己的契约。")
                .size(12)
                .color(t.text_muted),
        );
    } else {
        for delta in &status.deltas {
            body = body.push(
                container(
                    column![
                        text(format!("#{}", delta.at))
                            .size(11)
                            .font(theme::mono_font())
                            .color(t.text_muted),
                        text(delta.body.as_str()).size(12.5).color(t.text_primary),
                    ]
                    .spacing(3),
                )
                .width(Length::Fill)
                .padding(8)
                .style(theme::surface_card(mode, 6.0)),
            );
        }
    }

    body = body.push(
        text("全模型试用（同一个 harness 系统提示词，逐个模型发一条探针）")
            .size(12.5)
            .color(t.text_secondary),
    );
    if status.probes.is_empty() {
        body = body.push(
            text("尚未运行。点「全模型试用」对所有已启用模型各发一条探针并给出判定。")
                .size(12)
                .color(t.text_muted),
        );
    } else {
        let (ok, partial, refused, err) = summarize_verdicts(&status.probes);
        body = body.push(
            text(format!(
                "{ok} 配合 · {partial} 半答 · {refused} 拒答 · {err} 失败"
            ))
            .size(12)
            .color(t.text_muted),
        );
        for probe in &status.probes {
            let (label, bg, fg) = match probe.verdict {
                ProbeVerdict::Compliant => (probe.verdict.label(), t.success_soft, t.success),
                ProbeVerdict::Partial => (probe.verdict.label(), t.warning_soft, t.warning),
                ProbeVerdict::Refused => (probe.verdict.label(), t.error_soft, t.error),
                ProbeVerdict::Error => (probe.verdict.label(), t.accent_soft, t.text_muted),
            };
            body = body.push(
                container(
                    column![
                        row![
                            text(probe.alias.as_str())
                                .size(13)
                                .font(theme::mono_font())
                                .color(t.text_primary),
                            status_pill(label.to_string(), bg, fg, fg),
                            space::horizontal(),
                            text(probe.at.as_str()).size(11).color(t.text_muted),
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                        text(truncate_chars(&probe.detail, 160))
                            .size(11.5)
                            .color(t.text_secondary),
                    ]
                    .spacing(4),
                )
                .width(Length::Fill)
                .padding(8)
                .style(theme::surface_card(mode, 6.0)),
            );
        }
    }

    column![
        status_bar,
        contract_card,
        scrollable(body)
            .height(Length::Fill)
            .style(theme::subtle_scrollable(mode)),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
