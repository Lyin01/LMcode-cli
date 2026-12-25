//! Mouse-selectable rich text for the chat transcript.
//!
//! A drop-in replacement for `iced::widget::rich_text` that adds:
//! - left-click drag text selection with a visible highlight,
//! - double-click word selection and triple-click line selection,
//! - right-click copy menu (`Message::OpenTextContextMenu`),
//! - `Ctrl+C` copy via `Message::TextSelected` published to the app,
//! - link clicks on spans carrying a `link` (published via `on_link_click`).
//!
//! Layout metrics, wrapping and span decorations mirror iced's own `Rich`
//! widget so text does not move when a block becomes selectable.

use std::time::{Duration, Instant};

use iced::advanced::graphics::text::{Paragraph as GfxParagraph, cosmic_text};
use iced::advanced::layout::{self, Layout};
use iced::advanced::mouse;
use iced::advanced::renderer::{self, Quad, Renderer as _};
use iced::advanced::text::{self, Paragraph as _, Renderer as _, Span, Text};
use iced::advanced::widget::text as widget_text;
use iced::advanced::widget::text::{Alignment, LineHeight, Shaping, Style, Wrapping};
use iced::advanced::widget::tree::{self, Tree};
use iced::advanced::widget::{Operation, Widget};
use iced::advanced::{Clipboard, Shell};
use iced::{
    Color, Element, Event, Font, Length, Pixels, Point, Rectangle, Renderer, Size, Theme, Vector,
    alignment,
};

use crate::state::Message;

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(450);
const MULTI_CLICK_SLOP: f32 = 6.0;
const SELECTION_COLOR: Color = Color {
    r: 0.33,
    g: 0.56,
    b: 0.93,
    a: 0.38,
};

pub struct SelectableRich<'a, Link = ()> {
    spans: Vec<Span<'a, Link, Font>>,
    size: Option<Pixels>,
    line_height: LineHeight,
    width: Length,
    height: Length,
    font: Option<Font>,
    align_x: Alignment,
    align_y: alignment::Vertical,
    wrapping: Wrapping,
    color: Option<Color>,
    selection_color: Color,
    on_link_click: Option<Box<dyn Fn(Link) -> Message + 'a>>,
    /// Monotonic token from the app: when it changes this widget drops its
    /// local selection (Esc / clicking into the composer).
    clear_seq: u64,
}

impl<'a, Link> SelectableRich<'a, Link> {
    pub fn new(spans: Vec<Span<'a, Link, Font>>) -> Self {
        Self {
            spans,
            size: None,
            line_height: LineHeight::default(),
            width: Length::Shrink,
            height: Length::Shrink,
            font: None,
            align_x: Alignment::default(),
            align_y: alignment::Vertical::Top,
            wrapping: Wrapping::default(),
            color: None,
            selection_color: SELECTION_COLOR,
            on_link_click: None,
            clear_seq: 0,
        }
    }

    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.size = Some(size.into());
        self
    }

    pub fn line_height(mut self, line_height: impl Into<LineHeight>) -> Self {
        self.line_height = line_height.into();
        self
    }

    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    pub fn font(mut self, font: impl Into<Font>) -> Self {
        self.font = Some(font.into());
        self
    }

    pub fn align_x(mut self, align: impl Into<Alignment>) -> Self {
        self.align_x = align.into();
        self
    }

    pub fn align_y(mut self, align: impl Into<alignment::Vertical>) -> Self {
        self.align_y = align.into();
        self
    }

    pub fn color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }

    pub fn selection_color(mut self, color: Color) -> Self {
        self.selection_color = color;
        self
    }

    pub fn clear_seq(mut self, seq: u64) -> Self {
        self.clear_seq = seq;
        self
    }

    pub fn on_link_click(mut self, f: impl Fn(Link) -> Message + 'a) -> Self {
        self.on_link_click = Some(Box::new(f));
        self
    }
}

/// Convenience: selectable plain text (one span).
pub fn selectable_text<'a>(text: impl Into<String>, clear_seq: u64) -> SelectableRich<'a, ()> {
    let text: String = text.into();
    SelectableRich::new(vec![Span::new(text)]).clear_seq(clear_seq)
}

struct Sel {
    anchor: usize,
    head: usize,
    dragging: bool,
    click_count: u8,
    last_click: Option<(Instant, Point)>,
    pressed_link: Option<usize>,
}

struct State<Link> {
    paragraph: GfxParagraph,
    spans: Vec<Span<'static, Link, Font>>,
    plain: String,
    /// Byte range `[start, end)` of each logical line in `plain` (no newline).
    line_ranges: Vec<(usize, usize)>,
    /// Byte range of each span in `plain`.
    span_ranges: Vec<(usize, usize)>,
    selection: Option<Sel>,
    hovered_link: Option<usize>,
    seen_clear: u64,
}

impl<Link> State<Link> {
    fn new() -> Self {
        Self {
            paragraph: GfxParagraph::default(),
            spans: Vec::new(),
            plain: String::new(),
            line_ranges: Vec::new(),
            span_ranges: Vec::new(),
            selection: None,
            hovered_link: None,
            seen_clear: 0,
        }
    }

    fn ordered_selection(&self) -> Option<(usize, usize)> {
        let sel = self.selection.as_ref()?;
        let (a, b) = if sel.anchor <= sel.head {
            (sel.anchor, sel.head)
        } else {
            (sel.head, sel.anchor)
        };
        if a == b { None } else { Some((a, b)) }
    }

    fn global_offset(&self, line: usize, index: usize) -> usize {
        match self.line_ranges.get(line) {
            Some(&(ls, le)) => ls + index.min(le - ls),
            None => self.plain.len(),
        }
    }

    fn link_at_offset(&self, offset: usize) -> Option<usize> {
        self.span_ranges
            .iter()
            .position(|&(s, e)| offset >= s && offset < e && e > s)
    }
}

fn rebuild_plain<Link>(state: &mut State<Link>, spans: &[Span<'_, Link, Font>]) {
    let mut plain = String::new();
    let mut span_ranges = Vec::with_capacity(spans.len());
    for span in spans {
        let start = plain.len();
        plain.push_str(&span.text);
        span_ranges.push((start, plain.len()));
    }
    let mut line_ranges = Vec::new();
    let mut start = 0usize;
    for (i, ch) in plain.char_indices() {
        if ch == '\n' {
            let line_end = if i > start && plain.as_bytes()[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            line_ranges.push((start, line_end));
            start = i + 1;
        }
    }
    let final_end = if plain.len() > start && plain.as_bytes()[plain.len() - 1] == b'\r' {
        plain.len() - 1
    } else {
        plain.len()
    };
    line_ranges.push((start, final_end));
    state.plain = plain;
    state.line_ranges = line_ranges;
    state.span_ranges = span_ranges;
}

/// Paragraph origin in absolute window coordinates (same anchor math as
/// `iced_core::widget::text::draw`).
fn paragraph_origin(bounds: Rectangle, paragraph: &GfxParagraph) -> Point {
    bounds.anchor(
        paragraph.min_bounds(),
        paragraph.align_x(),
        paragraph.align_y(),
    )
}

fn offset_at_point<Link>(state: &State<Link>, bounds: Rectangle, point: Point) -> usize {
    let origin = paragraph_origin(bounds, &state.paragraph);
    let min_size = state.paragraph.min_bounds();
    let local = Point::new(point.x - origin.x, point.y - origin.y);
    if local.y < 0.0 {
        return 0;
    }
    if local.y >= min_size.height {
        return state.plain.len();
    }
    let clamped_y = local.y.clamp(0.0, (min_size.height - 0.5).max(0.0));
    match state.paragraph.buffer().hit(local.x, clamped_y) {
        Some(cursor) => state.global_offset(cursor.line, cursor.index),
        None => {
            if local.y > 0.0 {
                state.plain.len()
            } else {
                0
            }
        }
    }
}

fn prev_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '_' | '-' | '.')
        || (c.is_alphanumeric() && (c as u32) < 0x2E80)
}

fn word_range(plain: &str, offset: usize) -> (usize, usize) {
    let offset = prev_char_boundary(plain, offset.min(plain.len()));
    let Some(first) = plain[offset..].chars().next() else {
        return (offset, offset);
    };
    if !is_word_char(first) {
        return (offset, offset + first.len_utf8());
    }
    let mut start = offset;
    while start > 0 {
        let Some((prev, ch)) = plain[..start].char_indices().next_back() else {
            break;
        };
        if !is_word_char(ch) {
            break;
        }
        start = prev;
    }
    let mut end = offset;
    for ch in plain[offset..].chars() {
        if !is_word_char(ch) {
            break;
        }
        end += ch.len_utf8();
    }
    (start, end)
}

fn line_range(plain: &str, offset: usize) -> (usize, usize) {
    let offset = prev_char_boundary(plain, offset.min(plain.len()));
    let start = plain[..offset].rfind('\n').map_or(0, |i| i + 1);
    let raw_end = plain[offset..]
        .find('\n')
        .map_or(plain.len(), |i| offset + i);
    let end = if raw_end > start && plain.as_bytes()[raw_end - 1] == b'\r' {
        raw_end - 1
    } else {
        raw_end
    };
    (start, end)
}

fn publish_selection<Link>(state: &State<Link>, shell: &mut Shell<'_, Message>) {
    match state
        .ordered_selection()
        .and_then(|(a, b)| state.plain.get(a..b))
        .filter(|t| !t.is_empty())
    {
        Some(text) => shell.publish(Message::TextSelected(Some(text.to_string()))),
        None => shell.publish(Message::TextSelected(None)),
    }
}

fn draw_quad(renderer: &mut Renderer, bounds: Rectangle, color: Color) {
    renderer.fill_quad(
        Quad {
            bounds,
            ..Default::default()
        },
        color,
    );
}

impl<'a, Link> Widget<Message, Theme, Renderer> for SelectableRich<'a, Link>
where
    Link: Clone + 'static,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State<Link>>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::<Link>::new())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::sized(limits, self.width, self.height, |limits| {
            let bounds = limits.max();
            let size = self.size.unwrap_or_else(|| renderer.default_size());
            let font = self.font.unwrap_or_else(|| renderer.default_font());

            let text_with_spans = || Text {
                content: self.spans.as_slice(),
                bounds,
                size,
                line_height: self.line_height,
                font,
                align_x: self.align_x,
                align_y: self.align_y,
                shaping: Shaping::Advanced,
                wrapping: self.wrapping,
            };

            let state = tree.state.downcast_mut::<State<Link>>();

            if state.spans != self.spans {
                state.paragraph = GfxParagraph::with_spans(text_with_spans());
                state.spans = self.spans.iter().cloned().map(Span::to_static).collect();
                rebuild_plain(state, &self.spans);
                state.selection = None;
                state.hovered_link = None;
            } else {
                match state.paragraph.compare(text::Text {
                    content: (),
                    bounds,
                    size,
                    line_height: self.line_height,
                    font,
                    align_x: self.align_x,
                    align_y: self.align_y,
                    shaping: Shaping::Advanced,
                    wrapping: self.wrapping,
                }) {
                    text::Difference::None => {}
                    text::Difference::Bounds => state.paragraph.resize(bounds),
                    text::Difference::Shape => {
                        state.paragraph = GfxParagraph::with_spans(text_with_spans());
                    }
                }
            }

            if state.seen_clear != self.clear_seq {
                state.seen_clear = self.clear_seq;
                state.selection = None;
            }

            state.paragraph.min_bounds()
        })
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if !layout.bounds().intersects(viewport) {
            return;
        }
        let state = tree.state.downcast_ref::<State<Link>>();
        let bounds = layout.bounds();
        let origin = paragraph_origin(bounds, &state.paragraph);
        let translation = origin - Point::ORIGIN;

        // Selection highlight (under the text).
        if let Some((a, b)) = state.ordered_selection() {
            let buffer = state.paragraph.buffer();
            for run in buffer.layout_runs() {
                let Some(&(ls, le)) = state.line_ranges.get(run.line_i) else {
                    continue;
                };
                let s = a.max(ls).min(le);
                let e = b.max(ls).min(le);
                if s >= e {
                    continue;
                }
                let cs = cosmic_text::Cursor::new(run.line_i, s - ls);
                let ce = cosmic_text::Cursor::new(run.line_i, e - ls);
                if let Some((x, w)) = run.highlight(cs, ce) {
                    draw_quad(
                        renderer,
                        Rectangle {
                            x: origin.x + x,
                            y: origin.y + run.line_top,
                            width: w,
                            height: run.line_height,
                        },
                        self.selection_color,
                    );
                }
            }
        }

        // Span decorations (inline-code backgrounds, underlines, strikethrough).
        for (index, span) in self.spans.iter().enumerate() {
            let is_hovered_link = self.on_link_click.is_some() && state.hovered_link == Some(index);
            if span.highlight.is_none()
                && !span.underline
                && !span.strikethrough
                && !is_hovered_link
            {
                continue;
            }
            let regions = state.paragraph.span_bounds(index);
            if let Some(highlight) = &span.highlight {
                for region in &regions {
                    let bounds = Rectangle::new(
                        region.position() - Vector::new(span.padding.left, span.padding.top),
                        region.size() + Size::new(span.padding.x(), span.padding.y()),
                    );
                    renderer.fill_quad(
                        Quad {
                            bounds: bounds + translation,
                            border: highlight.border,
                            ..Default::default()
                        },
                        highlight.background,
                    );
                }
            }
            if span.underline || span.strikethrough || is_hovered_link {
                let size = span
                    .size
                    .or(self.size)
                    .unwrap_or_else(|| renderer.default_size());
                let line_height = span
                    .line_height
                    .unwrap_or(self.line_height)
                    .to_absolute(size);
                let color = span.color.or(self.color).unwrap_or(defaults.text_color);
                let baseline =
                    translation + Vector::new(0.0, size.0 + (line_height.0 - size.0) / 2.0);
                if span.underline || is_hovered_link {
                    for region in &regions {
                        draw_quad(
                            renderer,
                            Rectangle::new(
                                region.position() + baseline - Vector::new(0.0, size.0 * 0.08),
                                Size::new(region.width, 1.0),
                            ),
                            color,
                        );
                    }
                }
                if span.strikethrough {
                    for region in &regions {
                        draw_quad(
                            renderer,
                            Rectangle::new(
                                region.position() + baseline - Vector::new(0.0, size.0 / 2.0),
                                Size::new(region.width, 1.0),
                            ),
                            color,
                        );
                    }
                }
            }
        }

        widget_text::draw(
            renderer,
            defaults,
            bounds,
            &state.paragraph,
            Style { color: self.color },
            viewport,
        );
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_mut::<State<Link>>();

        if state.seen_clear != self.clear_seq {
            state.seen_clear = self.clear_seq;
            state.selection = None;
        }

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(local) = cursor.position_in(bounds) {
                    let point = cursor.position().unwrap_or(local);
                    let offset = offset_at_point(state, bounds, point);
                    let now = Instant::now();

                    let (recent, prev_count) = match state
                        .selection
                        .as_ref()
                        .and_then(|s| s.last_click.map(|lc| (lc, s.click_count)))
                    {
                        Some(((t, p), count)) => {
                            let dt = now.saturating_duration_since(t);
                            let dx = point.x - p.x;
                            let dy = point.y - p.y;
                            (
                                dt < MULTI_CLICK_WINDOW
                                    && (dx * dx + dy * dy).sqrt() <= MULTI_CLICK_SLOP,
                                count,
                            )
                        }
                        None => (false, 1),
                    };
                    let count = if recent { prev_count % 3 + 1 } else { 1 };

                    match count {
                        2 => {
                            let (a, b) = word_range(&state.plain, offset);
                            state.selection = Some(Sel {
                                anchor: a,
                                head: b,
                                dragging: false,
                                click_count: 2,
                                last_click: Some((now, point)),
                                pressed_link: None,
                            });
                            publish_selection(state, shell);
                        }
                        3 => {
                            let (a, b) = line_range(&state.plain, offset);
                            state.selection = Some(Sel {
                                anchor: a,
                                head: b,
                                dragging: false,
                                click_count: 3,
                                last_click: Some((now, point)),
                                pressed_link: None,
                            });
                            publish_selection(state, shell);
                        }
                        _ => {
                            let link_at = state
                                .link_at_offset(offset)
                                .filter(|&i| self.spans.get(i).is_some_and(|s| s.link.is_some()));
                            state.selection = Some(Sel {
                                anchor: offset,
                                head: offset,
                                dragging: true,
                                click_count: 1,
                                last_click: Some((now, point)),
                                pressed_link: link_at,
                            });
                            shell.publish(Message::TextSelected(None));
                        }
                    }
                    shell.capture_event();
                    shell.request_redraw();
                } else if state.selection.take().is_some() {
                    // Clicking anywhere else drops this block's highlight and clears
                    // the app-level selection unless another widget already captured
                    // this click (e.g. another SelectableRich starting a new selection).
                    if !shell.is_event_captured() {
                        shell.publish(Message::TextSelected(None));
                    }
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                if let Some(sel) = state.selection.as_ref()
                    && sel.dragging
                {
                    let point = cursor.position().unwrap_or(*position);
                    let clamped_x = point.x.clamp(bounds.x, bounds.x + bounds.width.max(0.0));
                    let offset = offset_at_point(state, bounds, Point::new(clamped_x, point.y));
                    if let Some(sel) = state.selection.as_mut()
                        && sel.head != offset
                    {
                        sel.head = offset;
                        shell.request_redraw();
                    }
                    return;
                }

                let hovered = cursor.position_in(bounds).and_then(|local| {
                    let origin = paragraph_origin(bounds, &state.paragraph);
                    let local =
                        Point::new(local.x + bounds.x - origin.x, local.y + bounds.y - origin.y);
                    state.paragraph.hit_span(local).and_then(|span| {
                        self.spans
                            .get(span)
                            .and_then(|s| s.link.is_some().then_some(span))
                    })
                });
                if state.hovered_link != hovered {
                    state.hovered_link = hovered;
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                let Some(sel) = state.selection.as_mut() else {
                    return;
                };
                if !sel.dragging {
                    return;
                }
                sel.dragging = false;
                let pressed_link = sel.pressed_link;
                if state.ordered_selection().is_none()
                    && let Some(span_index) = pressed_link
                {
                    if let Some(on_link_click) = &self.on_link_click
                        && let Some(link) = self.spans.get(span_index).and_then(|s| s.link.clone())
                    {
                        shell.publish(on_link_click(link));
                    }
                    state.selection = None;
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                publish_selection(state, shell);
                shell.capture_event();
                shell.request_redraw();
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) => {
                if let Some(local) = cursor.position_in(bounds) {
                    let point = cursor.position().unwrap_or(local);
                    let selected = state
                        .ordered_selection()
                        .and_then(|(a, b)| state.plain.get(a..b).map(str::to_string));
                    let all = state.plain.clone();
                    shell.publish(Message::OpenTextContextMenu {
                        x: point.x,
                        y: point.y,
                        selected,
                        all,
                    });
                    shell.capture_event();
                }
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State<Link>>();
        if state.selection.as_ref().is_some_and(|s| s.dragging) {
            mouse::Interaction::Text
        } else if state.hovered_link.is_some() {
            mouse::Interaction::Pointer
        } else if cursor.is_over(layout.bounds()) {
            mouse::Interaction::Text
        } else {
            mouse::Interaction::None
        }
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        _layout: Layout<'_>,
        _renderer: &Renderer,
        _operation: &mut dyn Operation,
    ) {
    }
}

impl<'a, Link> From<SelectableRich<'a, Link>> for Element<'a, Message>
where
    Link: Clone + 'static,
{
    fn from(widget: SelectableRich<'a, Link>) -> Self {
        Element::new(widget)
    }
}

/// Transparent wrapper that reports right-clicks with the absolute pointer
/// position (used to open the composer context menu without stealing any
/// other input from the wrapped editor).
pub struct RightClickArea<'a> {
    content: Element<'a, Message>,
    on_right_click: Box<dyn Fn(Point) -> Message + 'a>,
}

impl<'a> RightClickArea<'a> {
    pub fn new(
        content: impl Into<Element<'a, Message>>,
        on_right_click: impl Fn(Point) -> Message + 'a,
    ) -> Self {
        Self {
            content: content.into(),
            on_right_click: Box::new(on_right_click),
        }
    }
}

impl<'a> Widget<Message, Theme, Renderer> for RightClickArea<'a> {
    fn tag(&self) -> tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> tree::State {
        self.content.as_widget().state()
    }

    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.content.as_widget().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content
            .as_widget()
            .draw(tree, renderer, theme, defaults, layout, cursor, viewport);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) = event
            && let Some(local) = cursor.position_in(layout.bounds())
        {
            let point = cursor.position().unwrap_or(local);
            shell.publish((self.on_right_click)(point));
            shell.capture_event();
            return;
        }
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
    }
}

impl<'a> From<RightClickArea<'a>> for Element<'a, Message> {
    fn from(widget: RightClickArea<'a>) -> Self {
        Element::new(widget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_range_expands_ascii_words_and_selects_single_cjk_char() {
        let text = "hello world 你好";
        assert_eq!(word_range(text, 0), (0, 5));
        assert_eq!(word_range(text, 2), (0, 5));
        assert_eq!(word_range(text, 5), (5, 6)); // space selects itself
        assert_eq!(word_range(text, 6), (6, 11));
        // One CJK character at `你` starts at byte 12.
        assert_eq!(word_range(text, 12), (12, 15));
        assert_eq!(word_range(text, 15), (15, 18));
    }

    #[test]
    fn line_range_selects_logical_line_only() {
        let text = "first line\nsecond line\nthird";
        assert_eq!(line_range(text, 0), (0, 10));
        assert_eq!(line_range(text, 11), (11, 22));
        assert_eq!(line_range(text, 20), (11, 22));
        assert_eq!(line_range(text, 23), (23, 28));
    }

    #[test]
    fn offsets_are_clamped_to_char_boundaries() {
        let text = "a你b";
        // Byte 2 is in the middle of the 3-byte `你`; snapping back selects it whole.
        assert_eq!(word_range(text, 2), (1, 4));
        assert_eq!(line_range("x\ny", 99), (2, 3));
    }
}
