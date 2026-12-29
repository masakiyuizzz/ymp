//! Frame rendering for Cloud II (design §4.1 z-order).
//!
//! Order: base room (home or full page) → sheets → modals → transport bar →
//! toast. Layer stack decisions live in `model`; this module only paints.

pub mod file_picker;
pub mod footer;
pub mod header;
pub mod list;
pub mod online;
pub mod overlays;
pub mod pages;
pub mod queue;
pub mod settings;
pub mod stage;

use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::Frame;

use super::cover::{CoverEngine, CoverState};
use super::layout::{Layout, SizeClass};
use super::model::Model;
use super::overlay::{Overlay, OverlayKind};
use super::text;
use crate::theme::TokenId;

pub struct DrawCtx<'a> {
    pub layout: &'a Layout,
    pub cover: &'a CoverEngine,
    pub now: Instant,
}

/// Render one frame.
pub fn draw(frame: &mut Frame, model: &mut Model, layout: &Layout, cover: &CoverEngine, now: Instant) {
    let (cols, rows) = (layout.cols, layout.rows);
    let buf = frame.buffer_mut();
    if layout.size == SizeClass::TooSmall || cols == 0 || rows == 0 {
        pages::draw_too_small(buf, model, cols, rows);
        return;
    }
    let ctx = DrawCtx { layout, cover, now };
    // Backdrop-only preview: no chrome at all, just the active slot's backdrop.
    if model.bg_preview.active {
        settings::draw_bg_preview(buf, model, &ctx);
        return;
    }
    let layers = model.overlays.items();
    // Topmost full-window page owns the base room (so a stage stacked over
    // another full page renders the stage; popping it restores that page).
    let base_full = layers.iter().rposition(|o| o.kind() == OverlayKind::FullPage);

    match base_full.map(|i| &layers[i]) {
        Some(Overlay::Stage) => stage::draw(buf, model, &ctx),
        Some(page) => overlays::draw_page(buf, model, &ctx, page),
        None => list::draw(buf, model, &ctx),
    }
    let start = base_full.map(|i| i + 1).unwrap_or(0);
    for layer in &layers[start..] {
        match layer.kind() {
            OverlayKind::FullPage => overlays::draw_page(buf, model, &ctx, layer),
            OverlayKind::Sheet => queue::draw_sheet(buf, model, &ctx, layer),
            OverlayKind::Modal => overlays::draw_modal(buf, model, &ctx, layer),
        }
    }
    if model.transport_visible() {
        footer::draw(buf, model, &ctx);
    }
    overlays::draw_toast(buf, model, &ctx);
}

// ---- primitives -----------------------------------------------------------

/// Fill a rect with a style (glyphs untouched).
pub fn fill(buf: &mut Buffer, rect: Rect, style: Style) {
    let area = rect.intersection(*buf.area());
    if area.width == 0 || area.height == 0 {
        return;
    }
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[(x, y)].set_style(style);
        }
    }
}

/// Fill a rect with a style and blank glyphs (opaque surface).
pub fn clear_fill(buf: &mut Buffer, rect: Rect, style: Style) {
    let area = rect.intersection(*buf.area());
    if area.width == 0 || area.height == 0 {
        return;
    }
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            cell.reset();
            cell.set_symbol(" ");
            cell.set_style(style);
        }
    }
}

/// Reset every cell of a rect to an empty transparent cell (cover hole).
pub fn reset_cells(buf: &mut Buffer, rect: Rect) {
    let area = rect.intersection(*buf.area());
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[(x, y)].reset();
        }
    }
}

/// One horizontal rule across `rect.x..rect.x+rect.width`.
pub fn rule(buf: &mut Buffer, rect: Rect, style: Style, glyph: &str) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let y = rect.y;
    let area = *buf.area();
    if y < area.top() || y >= area.bottom() {
        return;
    }
    let x0 = rect.x.max(area.left());
    let x1 = (rect.x + rect.width).min(area.right());
    if x0 >= x1 {
        return;
    }
    for x in x0..x1 {
        let cell = &mut buf[(x, y)];
        cell.set_symbol(glyph);
        cell.set_style(style);
    }
}

/// Write text clipped to `max` columns; returns columns used.
pub fn put_text(buf: &mut Buffer, x: u16, y: u16, max: u16, value: &str, style: Style) -> u16 {
    if max == 0 {
        return 0;
    }
    let area = *buf.area();
    if y < area.top() || y >= area.bottom() || x >= area.right() {
        return 0;
    }
    let max = max.min(area.right() - x);
    let cut = text::truncate(value, max as usize);
    let width = text::width(&cut) as u16;
    buf.set_stringn(x, y, &cut, max as usize, style);
    width
}

/// Write text right-aligned so it ends at `end_x` (exclusive), clipped to `max`.
pub fn put_right(buf: &mut Buffer, end_x: u16, y: u16, max: u16, value: &str, style: Style) -> u16 {
    let width = text::width(value).min(max as usize) as u16;
    let x = end_x.saturating_sub(width);
    put_text(buf, x, y, width.max(1), value, style)
}

/// Write text centred inside `rect` on row `y`.
pub fn put_center(buf: &mut Buffer, rect: Rect, y: u16, value: &str, style: Style) {
    let width = text::width(value).min(rect.width as usize) as u16;
    let x = rect.x + rect.width.saturating_sub(width) / 2;
    put_text(buf, x, y, width.max(1), value, style);
}


// ---- row builder (used by the file picker renderer) -----------------------

/// Write one clipped, pre-styled line into a rect.
pub fn put(buf: &mut Buffer, rect: Rect, line: ratatui::text::Line<'static>) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    use ratatui::widgets::{Paragraph, Widget};
    Paragraph::new(line).render(rect, buf);
}

/// Column builder with display-width accounting, padding to a fixed width.
#[derive(Debug, Default)]
pub struct Row {
    spans: Vec<ratatui::text::Span<'static>>,
    used: usize,
}

impl Row {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn used(&self) -> usize {
        self.used
    }

    pub fn text(mut self, value: &str, style: Style, max: usize) -> Self {
        if max == 0 {
            return self;
        }
        let piece = text::truncate(value, max);
        self.used += text::width(&piece);
        self.spans.push(ratatui::text::Span::styled(piece, style));
        self
    }

    pub fn spaces(mut self, count: usize) -> Self {
        self.used += count;
        self.spans.push(ratatui::text::Span::raw(" ".repeat(count)));
        self
    }

    pub fn pad_to(mut self, col: usize) -> Self {
        let used = self.used;
        if col > used {
            self = self.spaces(col - used);
        }
        self
    }

    pub fn span(mut self, span: ratatui::text::Span<'static>) -> Self {
        self.used += text::width(span.content.as_ref());
        self.spans.push(span);
        self
    }

    pub fn finish(mut self, width: usize) -> ratatui::text::Line<'static> {
        let used = self.used;
        if used < width {
            self = self.spaces(width - used);
        }
        ratatui::text::Line::from(self.spans)
    }
}

// ---- shared style helpers -------------------------------------------------

pub fn bold(style: Style) -> Style {
    style.add_modifier(Modifier::BOLD)
}

/// Foreground/background pair where the base surface stays transparent while
/// a Kitty background image layer is visible (design §4.1: empty cells let the
/// normal/stage backdrop show through).
pub fn surface_style(model: &Model, fg: TokenId, bg: TokenId) -> Style {
    if model.background_image_active && bg == TokenId::BgBase {
        model.palette.fg(fg)
    } else {
        model.palette.pair(fg, bg)
    }
}

/// Cover rectangle is showing a real image this frame.
pub fn image_visible(cover: &CoverEngine) -> bool {
    matches!(cover.state(), CoverState::Ready) && cover.graphics.is_graphics()
}

/// Playing bar row 0 used by full-window pages and the stage (design §3.3).
pub fn playing_bar(buf: &mut Buffer, model: &Model, _ctx: &DrawCtx, width: u16, right_text: &str) {
    let pal = &model.palette;
    let style = pal.pair(TokenId::TextSecondary, TokenId::BgSurface);
    fill(buf, Rect::new(0, 0, width, 1), style);
    let state = model
        .status
        .as_ref()
        .map(|s| s.state)
        .unwrap_or(crate::daemon::PlaybackState::Stopped);
    let playing = state == crate::daemon::PlaybackState::Playing;
    let paused = state == crate::daemon::PlaybackState::Paused;
    let lang = model.lang;
    let dot = if playing { "●" } else if paused { "▮" } else { "○" };
    let lead = if playing {
        super::strings::tr(lang, "正在播放", "Now playing")
    } else if paused {
        super::strings::tr(lang, "已暂停", "Paused")
    } else {
        super::strings::tr(lang, "空闲", "Idle")
    };
    let mut x = 1;
    let dot_style = if playing {
        pal.fg(TokenId::StatePlaying)
    } else {
        pal.fg(TokenId::TextMuted)
    };
    x += put_text(buf, x, 0, width.saturating_sub(x), dot, bold(dot_style));
    x += put_text(buf, x, 0, width.saturating_sub(x), " ", style);
    x += put_text(buf, x, 0, width.saturating_sub(x), lead, bold(pal.fg(TokenId::TextPrimary)));
    x += put_text(buf, x, 0, width.saturating_sub(x), "  ", style);
    let (title, artist) = model
        .status
        .as_ref()
        .and_then(|s| s.track.as_ref())
        .map(|t| (t.title.clone(), t.artist.clone()))
        .unwrap_or_else(|| (super::strings::tr(lang, "未在播放", "Nothing playing").to_string(), String::new()));
    let now = if artist.is_empty() { title.clone() } else { format!("{title} — {artist}") };
    let time = format!("{} / {}", super::draw::fmt_time(model.position_ms()), super::draw::fmt_time(model.duration_ms()));
    let right_w = text::width(right_text).min(width as usize) as u16;
    let reserve = right_w + text::width(&time) as u16 + 4;
    let max_now = width.saturating_sub(x).saturating_sub(reserve);
    x += put_text(buf, x, 0, max_now, &now, pal.fg(TokenId::TextPrimary));
    let time_x = width.saturating_sub(right_w + 2 + text::width(&time) as u16 + 1);
    if time_x > x {
        put_text(buf, time_x, 0, text::width(&time) as u16, &time, pal.fg(TokenId::TextSecondary));
    }
    if !right_text.is_empty() {
        put_text(buf, width.saturating_sub(right_w + 1), 0, right_w, right_text, pal.fg(TokenId::TextMuted));
    }
}

/// `m:ss` / `h:mm:ss` time format from config.
pub fn fmt_time_config(ms: u64, format: crate::config::TimeFormat) -> String {
    let total = ms / 1000;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    match format {
        crate::config::TimeFormat::HhMmSs => format!("{h}:{m:02}:{s:02}"),
        crate::config::TimeFormat::MmSs => format!("{m:02}:{s:02}"),
        crate::config::TimeFormat::Auto => {
            if h > 0 {
                format!("{h}:{m:02}:{s:02}")
            } else {
                format!("{m}:{s:02}")
            }
        }
    }
}

pub fn fmt_time(ms: u64) -> String {
    let total = ms / 1000;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
