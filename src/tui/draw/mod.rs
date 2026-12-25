//! Frame rendering (design §2, §4, §6).
//!
//! Layer order follows design §6.7: background, panels, content, focus, scrim,
//! overlay, toast. The cover rectangle is cleared last inside the STAGE pass so
//! hard constraint H1 (no background, no glyph) always holds.

pub mod file_picker;
pub mod footer;
pub mod header;
pub mod list;
pub mod overlays;
pub mod pages;
pub mod queue;
pub mod settings;
pub mod stage;

use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Widget};
use ratatui::Frame;

use super::cover::{CoverEngine, CoverState};
use super::layout::Layout;
use super::model::Model;
use super::style::Palette;
use super::text;

pub struct DrawCtx<'a> {
    pub layout: &'a Layout,
    pub cover: &'a CoverEngine,
    pub now: Instant,
}

/// Render one frame.
pub fn draw(frame: &mut Frame, model: &mut Model, layout: &Layout, cover: &CoverEngine, now: Instant) {
    if layout.tiny {
        pages::draw_tiny(frame, model, layout);
        return;
    }
    if layout.too_small || !layout.is_usable() {
        pages::draw_too_small(frame, model, layout);
        return;
    }

    let settings_view = model.view == crate::core::view::BrowseView::Settings;
    if settings_view {
        super::settings::normalize(model);
        super::settings::sync_scroll(model, super::settings::visible_rows(layout));
    } else if let Some(rect) = layout.list {
        model.sync_offset(rect.height.saturating_sub(1));
    }
    // Sync the queue window height while the expanded queue panel is shown.
    if let Some(panel) = queue::panel_rect(model, layout) {
        if let Some(rows) = queue::rows_rect_in(panel) {
            model.sync_queue_offset(rows.height);
        }
    }

    let ctx = DrawCtx {
        layout,
        cover,
        now,
    };

    header::draw(frame, model, &ctx);
    if let Some(rect) = layout.sep_top {
        rule(frame, model, rect);
    }
    if settings_view {
        settings::draw(frame, model, &ctx);
    } else if model.library.tracks.is_empty() && model.rows.is_empty() {
        pages::draw_welcome(frame, model, layout);
    } else {
        list::draw(frame, model, &ctx);
    }
    stage::draw(frame, model, &ctx);
    queue::draw(frame, model, &ctx);
    if let Some(rect) = layout.left_divider {
        vertical_divider(frame, model, rect);
    }
    if let Some(rect) = layout.sep_bottom {
        rule(frame, model, rect);
    }
    footer::draw(frame, model, &ctx);
    overlays::draw(frame, model, &ctx);
}

/// Vertical pane divider / edge handle between the left pane and the stage.
pub fn vertical_divider(frame: &mut Frame, model: &Model, rect: Rect) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let pal = &model.palette;
    let dragging = model.drag_handle == super::model::DragHandle::LeftDivider;
    let style = if dragging {
        bold(pal.fg(crate::theme::TokenId::AccentPrimary))
    } else if model.left_collapsed || model.stage_collapsed {
        pal.fg(crate::theme::TokenId::BorderStrong)
    } else {
        pal.fg(crate::theme::TokenId::BorderSubtle)
    };
    let glyph = model.glyphs.vline();
    for y in rect.y..rect.y + rect.height {
        let row = Row::new().text(glyph, style, 1).finish(1);
        put(frame, Rect::new(rect.x, y, 1, 1), row);
    }
}

/// Horizontal rule between the bands (design §3.3).
pub fn rule(frame: &mut Frame, model: &Model, rect: Rect) {
    let glyph = model.glyphs.hline().to_string();
    let style = model.palette.fg(super::super::theme::TokenId::BorderSubtle);
    let line = Line::from(Span::styled(glyph.repeat(rect.width as usize), style));
    put(frame, rect, line);
}

/// Write one line into a rect (clipped, no wrapping).
pub fn put(frame: &mut Frame, rect: Rect, line: Line<'static>) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    Paragraph::new(line).render(rect, frame.buffer_mut());
    seal_wide_cells(frame.buffer_mut(), rect);
}

/// `Buffer::set_stringn` resets every cell a wide grapheme covers, which would
/// punch a transparent hole into an opaque panel, toast or scrim (design §6.7
/// L5). Hand those cells the background of the glyph that hides them; a cell
/// that was already `Reset` (the cover rectangle, H1) stays untouched.
fn seal_wide_cells(buf: &mut Buffer, rect: Rect) {
    let area = rect.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let width = text::width(buf[(x, y)].symbol());
            if width < 2 {
                continue;
            }
            let bg = buf[(x, y)].bg;
            if bg == Color::Reset {
                continue;
            }
            for offset in 1..width as u16 {
                let next = x + offset;
                if next >= area.right() {
                    break;
                }
                let cell = &mut buf[(next, y)];
                if cell.bg == Color::Reset {
                    cell.bg = bg;
                }
            }
        }
    }
}

/// Fill a rect with a style without touching the glyphs.
pub fn fill(frame: &mut Frame, rect: Rect, style: Style) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    frame.buffer_mut().set_style(rect, style);
}

/// Reset every cell of a rect to `Cell::EMPTY` (bg = Reset, no glyph).
pub fn clear(frame: &mut Frame, rect: Rect) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    frame.render_widget(Clear, rect);
}

/// Column builder: appends styled text with display-width accounting and pads
/// to the requested width so no stale glyph survives underneath.
#[derive(Debug, Default)]
pub struct Row {
    spans: Vec<Span<'static>>,
    used: usize,
}

impl Row {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn used(&self) -> usize {
        self.used
    }

    /// Append text, truncating to `max` columns.
    pub fn text(mut self, value: &str, style: Style, max: usize) -> Self {
        if max == 0 {
            return self;
        }
        let piece = text::truncate(value, max);
        self.used += text::width(&piece);
        self.spans.push(Span::styled(piece, style));
        self
    }

    /// Append text truncated to the remaining columns of `limit`.
    pub fn text_fit(self, value: &str, style: Style, limit: usize) -> Self {
        let remaining = limit.saturating_sub(self.used);
        self.text(value, style, remaining)
    }

    pub fn spaces(mut self, count: usize) -> Self {
        self.used += count;
        self.spans.push(Span::raw(" ".repeat(count)));
        self
    }

    /// Pad with spaces until column `col`.
    pub fn pad_to(mut self, col: usize) -> Self {
        let used = self.used;
        if col > used {
            self = self.spaces(col - used);
        }
        self
    }

    pub fn span(mut self, span: Span<'static>) -> Self {
        self.used += text::width(span.content.as_ref());
        self.spans.push(span);
        self
    }

    /// Reversed tag chip (design §3.1).
    pub fn tag(self, palette: &Palette, label: &str, token: super::super::theme::TokenId) -> Self {
        let text_value = palette.tag_text(label, token);
        let style = if palette.paints() {
            palette.tag(token)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        };
        self.span(Span::styled(text_value, style))
    }

    /// Finish, padding to `width` columns.
    pub fn finish(mut self, width: usize) -> Line<'static> {
        let used = self.used;
        if used < width {
            self = self.spaces(width - used);
        }
        Line::from(self.spans)
    }
}

/// Style helper: bold on top of a token foreground.
pub fn bold(style: Style) -> Style {
    style.add_modifier(Modifier::BOLD)
}

/// Cover rectangle is showing a real image this frame.
pub fn image_visible(cover: &CoverEngine) -> bool {
    matches!(cover.state(), CoverState::Ready) && cover.graphics.is_graphics()
}
