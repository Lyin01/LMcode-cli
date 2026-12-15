//! Rendering for the TUI: transcript, input line, status bar, approval modal.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthChar;

use crate::app::{App, PendingApproval, PendingQuestion, Status, TranscriptEntry};

/// Draw one frame.
pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let [transcript_area, input_area, status_area] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .areas(area);

    render_transcript(frame, app, transcript_area);
    render_input(frame, app, input_area);
    render_status(frame, app, status_area);

    if let Some(picker) = &app.picker {
        render_picker(frame, picker, area);
    }
    render_mention(frame, app, input_area);
    if app.mcp_panel {
        render_mcp_panel(frame, app, area);
    }
    if let Some(approval) = &app.pending_approval {
        render_approval(frame, approval, area);
    }
    if let Some(question) = &app.pending_question {
        render_question(frame, question, area);
    }
}

fn render_transcript(frame: &mut Frame, app: &App, area: Rect) {
    let lines = transcript_lines(app, area.width as usize);
    let viewport = area.height as usize;
    let total = lines.len();
    let max_scroll = total.saturating_sub(viewport);
    app.last_max_scroll
        .set(max_scroll.min(u16::MAX as usize) as u16);
    let offset = max_scroll.saturating_sub(app.scroll as usize);
    let paragraph = Paragraph::new(lines).scroll(((offset.min(u16::MAX as usize)) as u16, 0));
    frame.render_widget(paragraph, area);
}

fn entry_fingerprint(entry: &TranscriptEntry) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match entry {
        TranscriptEntry::User(text) => {
            0u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        TranscriptEntry::Assistant { text, thinking } => {
            1u8.hash(&mut hasher);
            text.hash(&mut hasher);
            thinking.hash(&mut hasher);
        }
        TranscriptEntry::Tool {
            name,
            arguments,
            result,
            ..
        } => {
            2u8.hash(&mut hasher);
            name.hash(&mut hasher);
            arguments.hash(&mut hasher);
            if let Some(res) = result {
                res.ok.hash(&mut hasher);
                res.text.hash(&mut hasher);
            } else {
                0u8.hash(&mut hasher);
            }
        }
        TranscriptEntry::Notice(text) => {
            3u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        TranscriptEntry::Error(text) => {
            4u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn render_entry(entry: &TranscriptEntry, width: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    match entry {
        TranscriptEntry::User(text) => {
            for (index, line) in wrap_text(text, width.saturating_sub(2))
                .into_iter()
                .enumerate()
            {
                let prefix = if index == 0 { "❯ " } else { "  " };
                lines.push(Line::from(vec![
                    Span::styled(prefix, Style::default().fg(Color::Cyan)),
                    Span::raw(line),
                ]));
            }
        }
        TranscriptEntry::Assistant { text, thinking } => {
            if !thinking.is_empty() {
                for line in wrap_text(thinking, width.saturating_sub(4)) {
                    lines.push(Line::from(Span::styled(
                        format!("  💭 {line}"),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            for line in crate::markdown::render_markdown(text, width) {
                lines.push(line);
            }
        }
        TranscriptEntry::Tool {
            name,
            arguments,
            result,
            ..
        } => {
            let clean_name = sanitize_single_line(name);
            let name_width = display_width(&clean_name);
            let budget = width.saturating_sub(name_width + 6).max(8);
            let clean_args = sanitize_single_line(arguments);
            let args = truncate_chars(&clean_args, budget);
            lines.push(Line::from(vec![
                Span::styled("  ⚙ ", Style::default().fg(Color::Yellow)),
                Span::styled(
                    clean_name.clone(),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {args}"), Style::default().fg(Color::DarkGray)),
            ]));
            if let Some(result) = result {
                let (mark, color) = if result.ok {
                    ("✓", Color::Green)
                } else {
                    ("✗", Color::Red)
                };
                lines.push(Line::from(Span::styled(
                    format!("    {mark} {clean_name}"),
                    Style::default().fg(color),
                )));
                lines.extend(crate::diff::render_tool_result(&result.text, width));
            }
        }
        TranscriptEntry::Notice(text) => {
            for line in wrap_text(text, width.saturating_sub(2)) {
                lines.push(Line::from(Span::styled(
                    format!("  {line}"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        TranscriptEntry::Error(text) => {
            for line in wrap_text(text, width.saturating_sub(2)) {
                lines.push(Line::from(Span::styled(
                    format!("  error: {line}"),
                    Style::default().fg(Color::Red),
                )));
            }
        }
    }
    lines
}

/// Flatten the transcript into renderable lines for the given width, reusing
/// cached per-entry lines when width and entry content are unchanged.
pub fn transcript_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut cache = app.render_cache.borrow_mut();
    if cache.width != width {
        cache.width = width;
        cache.entries.clear();
    }
    cache.entries.truncate(app.transcript.len());

    let mut lines: Vec<Line<'static>> = Vec::new();
    for (index, entry) in app.transcript.iter().enumerate() {
        let fp = entry_fingerprint(entry);
        let needs_render = cache
            .entries
            .get(index)
            .is_none_or(|cached| cached.fingerprint != fp);
        if needs_render {
            let rendered = render_entry(entry, width);
            if index < cache.entries.len() {
                cache.entries[index] = crate::app::CachedEntry {
                    fingerprint: fp,
                    lines: rendered,
                };
            } else {
                cache.entries.push(crate::app::CachedEntry {
                    fingerprint: fp,
                    lines: rendered,
                });
            }
        }
        lines.extend(cache.entries[index].lines.iter().cloned());
    }
    lines
}

/// Slice a single-line input buffer horizontally around the cursor so long
/// prompts remain visible inside `viewport_width` columns. Returns the visible
/// text slice and the cursor's column offset within the viewport.
pub fn visible_input_slice(
    text: &str,
    cursor_chars: usize,
    viewport_width: usize,
) -> (String, u16) {
    let viewport = viewport_width.max(1);
    let chars: Vec<(char, usize)> = text
        .chars()
        .map(|ch| (ch, UnicodeWidthChar::width(ch).unwrap_or(0)))
        .collect();
    let cursor = cursor_chars.min(chars.len());
    let cursor_col: usize = chars[..cursor].iter().map(|(_, w)| *w).sum();
    let max_cursor_col = viewport.saturating_sub(1);
    let scroll_cols = cursor_col.saturating_sub(max_cursor_col);

    let mut visible = String::new();
    let mut col = 0usize;
    let mut visible_width = 0usize;
    let mut first_shown_col: Option<usize> = None;
    for (ch, w) in chars {
        let next_col = col + w;
        // Skip characters that begin before `scroll_cols` so double-width CJK
        // characters are never half-clipped (which would shift the cursor left).
        if col < scroll_cols {
            col = next_col;
            continue;
        }
        if first_shown_col.is_none() && w == 0 {
            // Do not orphan a combining mark whose base character was scrolled off.
            col = next_col;
            continue;
        }
        if visible_width + w > viewport {
            break;
        }
        if first_shown_col.is_none() {
            first_shown_col = Some(col);
        }
        visible.push(ch);
        visible_width += w;
        col = next_col;
    }
    let anchor = first_shown_col.unwrap_or(cursor_col);
    let rel_cursor = cursor_col.saturating_sub(anchor).min(max_cursor_col);
    (visible, rel_cursor as u16)
}

fn render_input(frame: &mut Frame, app: &App, area: Rect) {
    let (border_style, title) = if app.status == Status::Generating {
        (
            Style::default().fg(Color::Yellow),
            " input (Enter steer · Esc cancel) ",
        )
    } else {
        (Style::default().fg(Color::Cyan), " input ")
    };
    let block = Block::bordered()
        .border_style(border_style)
        .title(Span::styled(title, Style::default().fg(Color::DarkGray)));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let (visible, rel_cursor) =
        visible_input_slice(app.input.buffer(), app.input.cursor(), inner.width as usize);
    frame.render_widget(Paragraph::new(visible), inner);

    let cursor_x = (inner.x + rel_cursor).min(inner.x + inner.width.saturating_sub(1));
    frame.set_cursor_position(Position::new(cursor_x, inner.y));
}

/// Draw the `@file` mention popup just above the input box.
fn render_mention(frame: &mut Frame, app: &App, input_area: Rect) {
    let Some(state) = &app.mention else {
        return;
    };
    const MAX_VISIBLE: usize = 8;
    let count = state.candidates.len().min(MAX_VISIBLE) as u16;
    let height = count + 2; // borders
    if input_area.y < height + 1 {
        return;
    }
    let width = (input_area.width.saturating_sub(2)).clamp(20, 60);
    let area = Rect::new(input_area.x, input_area.y - height, width, height);
    frame.render_widget(Clear, area);
    let start = state.selected.saturating_sub(MAX_VISIBLE - 1);
    let mut lines: Vec<Line> = Vec::new();
    for (index, candidate) in state
        .candidates
        .iter()
        .enumerate()
        .skip(start)
        .take(MAX_VISIBLE)
    {
        let selected = index == state.selected;
        let marker = if selected { "❯ " } else { "  " };
        let style = if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let clean_candidate = sanitize_single_line(candidate);
        lines.push(Line::from(vec![
            Span::styled(marker, Style::default().fg(Color::Cyan)),
            Span::styled(truncate_chars(&clean_candidate, width as usize - 4), style),
        ]));
    }
    let block = Block::bordered().title(" @files ");
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Draw the read-only `/mcp` panel listing connected servers and their tools.
fn render_mcp_panel(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.mcp_rows();
    let mut lines: Vec<Line> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let selected = index == app.mcp_selected;
        let pointer = if selected { "❯ " } else { "  " };
        match row {
            crate::app::McpRow::Server(server_index) => {
                let Some(server) = app.mcp_servers.get(*server_index) else {
                    continue;
                };
                let (marker, color) = match server.status.as_str() {
                    "connected" => ("●", Color::Green),
                    "failed" => ("✗", Color::Red),
                    _ => ("⏸", Color::Yellow),
                };
                let name_style = if selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan)
                };
                let clean_name = sanitize_single_line(&server.name);
                let policy_badge = server.policy_badge();
                let policy_color = match policy_badge {
                    "allow" => Color::Green,
                    "blocked" => Color::Red,
                    "ask" => Color::Yellow,
                    _ => Color::DarkGray,
                };
                lines.push(Line::from(vec![
                    Span::styled(pointer, Style::default().fg(Color::Cyan)),
                    Span::styled(format!("{marker} "), Style::default().fg(color)),
                    Span::styled(clean_name, name_style),
                    Span::styled(
                        format!(" · {} tool(s) ", server.tools.len()),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::styled(
                        format!("[{policy_badge}]"),
                        Style::default().fg(policy_color),
                    ),
                ]));
                if app.mcp_confirm.as_deref() == Some(server.name.as_str()) {
                    lines.push(Line::from(Span::styled(
                        "    press d again to uninstall",
                        Style::default().fg(Color::Yellow),
                    )));
                }
                if let Some(error) = &server.error {
                    lines.push(Line::from(Span::styled(
                        format!("    {}", sanitize_single_line(error)),
                        Style::default().fg(Color::Red),
                    )));
                }
                for tool in &server.tools {
                    lines.push(Line::from(Span::styled(
                        format!("    {}", sanitize_single_line(tool)),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            crate::app::McpRow::Recommended(recommendation_index) => {
                let Some(recommendation) =
                    crate::app::MCP_RECOMMENDATIONS.get(*recommendation_index)
                else {
                    continue;
                };
                let name_style = if selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                lines.push(Line::from(vec![
                    Span::styled(pointer, Style::default().fg(Color::Cyan)),
                    Span::styled("+ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(recommendation.display_name.to_string(), name_style),
                    Span::styled(
                        format!(" · {} (not installed)", recommendation.description),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "no MCP servers configured",
            Style::default().fg(Color::DarkGray),
        )));
    }
    let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = centered_rect(70, height, area);
    frame.render_widget(Clear, popup);
    let block = Block::bordered()
        .title(" MCP · Enter toggle/install · p policy · d uninstall · Esc close ");
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M tok", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

fn render_status(frame: &mut Frame, app: &App, area: Rect) {
    let status = match app.status {
        Status::Idle => "idle",
        Status::Generating => "generating…",
        Status::Interrupted => "interrupted",
    };
    let perm = match app.permission_mode {
        lmcode_core::config::PermissionMode::Manual => "manual",
        lmcode_core::config::PermissionMode::Auto => "auto",
        lmcode_core::config::PermissionMode::Yolo => "yolo",
    };
    let mut text = format!(" lmcode · {} · {status} · {perm}", app.model);
    if app.plan_active {
        text.push_str(" · [PLAN]");
    }
    if app.context_tokens > 0 {
        text.push_str(&format!(" · {}", format_tokens(app.context_tokens)));
    }
    if let Some(session) = &app.session_id {
        let short: String = session
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        text.push_str(&format!(" · {short}"));
    }
    let style = match app.status {
        Status::Idle => Style::default().fg(Color::DarkGray),
        Status::Generating => Style::default().fg(Color::Cyan),
        Status::Interrupted => Style::default().fg(Color::Yellow),
    };
    let line = truncate_chars(&text, area.width as usize);
    frame.render_widget(Paragraph::new(line).style(style), area);
}

fn render_question(frame: &mut Frame, pq: &PendingQuestion, area: Rect) {
    let Some(q) = pq.current_question() else {
        return;
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    let header_title = if q.header.trim().is_empty() {
        format!(" question {}/{} ", pq.current + 1, pq.questions.len())
    } else {
        format!(
            " {} ({}/{}) ",
            sanitize_single_line(&q.header),
            pq.current + 1,
            pq.questions.len()
        )
    };
    let popup_width = ((u32::from(area.width) * 78) / 100)
        .min(u32::from(area.width))
        .max(24.min(u32::from(area.width))) as u16;
    let inner_width = popup_width.saturating_sub(4).max(12) as usize;
    for line in wrap_text(&q.question, inner_width) {
        lines.push(Line::from(Span::styled(
            line,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(""));
    for (idx, opt) in q.options.iter().enumerate() {
        let selected = idx == pq.selected_option;
        let pointer = if selected { "❯ " } else { "  " };
        let check = if q.multi_select {
            if pq.multi_selected.get(idx).copied().unwrap_or(false) {
                "[x] "
            } else {
                "[ ] "
            }
        } else {
            ""
        };
        let label_style = if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::styled(pointer, Style::default().fg(Color::Cyan)),
            Span::styled(check, Style::default().fg(Color::Yellow)),
            Span::styled(sanitize_single_line(&opt.label), label_style),
        ]));
        if !opt.description.trim().is_empty() {
            lines.push(Line::from(Span::styled(
                format!("    {}", sanitize_single_line(&opt.description)),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    // Trailing "Other" option
    let other_selected = pq.is_other_selected();
    let other_pointer = if other_selected { "❯ " } else { "  " };
    let other_text = if pq.editing_custom {
        format!("Other: {}_", sanitize_single_line(&pq.custom_input))
    } else if pq.custom_input.is_empty() {
        "Other (custom answer)".to_string()
    } else {
        format!("Other: {}", sanitize_single_line(&pq.custom_input))
    };
    lines.push(Line::from(vec![
        Span::styled(other_pointer, Style::default().fg(Color::Cyan)),
        Span::styled(
            other_text,
            if other_selected {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            },
        ),
    ]));
    lines.push(Line::from(""));
    let hint = if pq.editing_custom {
        "type answer · Enter confirm · Esc back"
    } else if q.multi_select {
        "↑/↓ move · Space toggle · Enter submit · Esc dismiss"
    } else {
        "↑/↓ move · Enter select · Esc dismiss"
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(Color::DarkGray),
    )));

    let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2).max(6));
    let popup = centered_rect(78, height, area);
    frame.render_widget(Clear, popup);
    let paragraph = Paragraph::new(lines)
        .block(Block::bordered().title(header_title))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, popup);
}

fn render_approval(frame: &mut Frame, approval: &PendingApproval, area: Rect) {
    let popup_width = ((u32::from(area.width) * 76) / 100)
        .min(u32::from(area.width))
        .max(20.min(u32::from(area.width))) as u16;
    let inner_width = popup_width.saturating_sub(2).max(1) as usize;
    let clean_name = sanitize_single_line(&approval.name);
    let wrapped_args = wrap_text(&approval.arguments, inner_width);
    const MAX_ARG_LINES: usize = 6;
    let mut arg_lines: Vec<Line<'static>> = wrapped_args
        .iter()
        .take(MAX_ARG_LINES)
        .cloned()
        .map(Line::from)
        .collect();
    if wrapped_args.len() > MAX_ARG_LINES {
        arg_lines.push(Line::from(Span::styled(
            format!("… ({} more line(s))", wrapped_args.len() - MAX_ARG_LINES),
            Style::default().fg(Color::DarkGray),
        )));
    }
    let desired_height = (arg_lines.len() as u16 + 6).min(area.height.saturating_sub(2).max(5));
    let popup = centered_rect(76, desired_height, area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(Span::styled(
            clean_name,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    lines.extend(arg_lines);
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("[y]", Style::default().fg(Color::Green)),
        Span::raw(" approve   "),
        Span::styled("[n]", Style::default().fg(Color::Red)),
        Span::raw(" deny"),
    ]));
    let paragraph = Paragraph::new(lines)
        .block(Block::bordered().title(" tool approval "))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, popup);
}

fn render_picker(frame: &mut Frame, picker: &crate::picker::Picker, area: Rect) {
    let height =
        ((u32::from(area.height) * 60) / 100).clamp(5, u32::from(area.height.max(5))) as u16;
    let popup = centered_rect(70, height, area);
    frame.render_widget(Clear, popup);
    let (start, count) = picker.window(popup.height.saturating_sub(2) as usize);
    let mut lines: Vec<Line> = Vec::new();
    for (offset, item) in picker.items[start..start + count].iter().enumerate() {
        let selected = start + offset == picker.selected;
        let marker = if selected { "❯ " } else { "  " };
        let label_style = if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let clean_label = sanitize_single_line(&item.label);
        let clean_detail = sanitize_single_line(&item.detail);
        lines.push(Line::from(vec![
            Span::styled(marker, Style::default().fg(Color::Cyan)),
            Span::styled(clean_label, label_style),
            Span::styled(
                format!("  {clean_detail}"),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    let title = format!(
        " {} (↑/↓ · Enter · Esc) ",
        sanitize_single_line(&picker.title)
    );
    let paragraph = Paragraph::new(lines).block(Block::bordered().title(title));
    frame.render_widget(paragraph, popup);
}

fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let width =
        ((u32::from(area.width) * u32::from(percent_x)) / 100).min(u32::from(area.width)) as u16;
    let height = height.min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

fn sanitize_single_line(text: &str) -> String {
    crate::markdown::sanitize_terminal_text(text).replace('\n', " ")
}

fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(0))
        .sum()
}

/// Wrap text to `width` display columns, preserving explicit newlines and
/// sanitizing tabs and ANSI control sequences.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let sanitized = crate::markdown::sanitize_terminal_text(text);
    let width = width.max(1);
    let mut result = Vec::new();
    for raw_line in sanitized.split('\n') {
        if raw_line.is_empty() {
            result.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0usize;
        for character in raw_line.chars() {
            let char_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if current_width + char_width > width && !current.is_empty() {
                result.push(std::mem::take(&mut current));
                current_width = 0;
            }
            current.push(character);
            current_width += char_width;
        }
        result.push(current);
    }
    result
}

fn truncate_chars(text: &str, max_cols: usize) -> String {
    if display_width(text) <= max_cols {
        return text.to_string();
    }
    if max_cols == 0 {
        return String::new();
    }
    let limit = max_cols.saturating_sub(1);
    let mut truncated = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > limit {
            break;
        }
        truncated.push(ch);
        used += w;
    }
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_ascii_and_cjk_by_display_width() {
        assert_eq!(wrap_text("abcdef", 3), vec!["abc", "def"]);
        // CJK characters occupy two columns each.
        assert_eq!(wrap_text("你好世界", 4), vec!["你好", "世界"]);
        assert_eq!(wrap_text("ab你cd", 4), vec!["ab你", "cd"]);
    }

    #[test]
    fn wrap_preserves_explicit_newlines() {
        assert_eq!(wrap_text("a\n\nb", 10), vec!["a", "", "b"]);
    }

    #[test]
    fn wrap_never_loops_on_oversized_characters() {
        assert_eq!(wrap_text("你", 1), vec!["你"]);
    }

    #[test]
    fn wrap_sanitizes_tabs_and_ansi_escape_sequences() {
        assert_eq!(
            wrap_text("\x1b[31mred\x1b[0m\ttext", 40),
            vec!["red    text"]
        );
    }

    #[test]
    fn visible_input_scrolls_horizontally_when_cursor_exceeds_viewport() {
        let (slice, cursor_x) = visible_input_slice("abcdefghij", 10, 5);
        assert_eq!(slice, "ghij");
        assert_eq!(cursor_x, 4);

        let (slice, cursor_x) = visible_input_slice("abcdefghij", 2, 5);
        assert_eq!(slice, "abcde");
        assert_eq!(cursor_x, 2);
    }

    #[test]
    fn truncation_marks_elision() {
        assert_eq!(truncate_chars("abcdef", 4), "abc…");
        assert_eq!(truncate_chars("abc", 4), "abc");
        // Display-width aware truncation for CJK double-width glyphs.
        assert_eq!(truncate_chars("你好世界", 5), "你好…");
    }

    #[test]
    fn visible_input_aligns_cjk_cursor_without_half_clipping() {
        let (slice, cursor_x) = visible_input_slice("你好", 2, 4);
        assert_eq!(slice, "好");
        assert_eq!(cursor_x, 2);

        let (slice, cursor_x) = visible_input_slice("a你好世界", 3, 5);
        assert_eq!(slice, "你好");
        assert_eq!(cursor_x, 4);
    }

    #[test]
    fn centered_rect_does_not_overflow_on_wide_terminals() {
        let wide = Rect::new(0, 0, 1200, 40);
        let popup = centered_rect(76, 10, wide);
        assert_eq!(popup.width, 912);
        assert_eq!(popup.height, 10);
    }
}
