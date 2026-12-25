//! Stage: cover column (cover + track info + spectrum) and the lyrics column,
//! drawn as one centred visual group on the right side of the body.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

use crate::config::{BackgroundMode, SpectrumStyle};
use crate::daemon::protocol::format_mm_ss;
use crate::theme::TokenId;

use super::super::cover::CoverState;
use super::super::layout::Layout;
use super::super::model::Model;
use super::super::strings::tr;
use super::super::text;
use super::{clear, fill, put, DrawCtx, Row};

/// Effective top line of the lyrics panel for the current scroll state.
pub fn lyrics_effective_scroll(model: &Model, body_height: usize, now: std::time::Instant) -> usize {
    let total = if model.lyrics.lines.is_empty() {
        model.lyrics.plain.len()
    } else {
        model.lyrics.lines.len()
    };
    if total == 0 {
        return 0;
    }
    let manual = model
        .lyrics_manual_until
        .map(|until| now < until)
        .unwrap_or(false);
    if manual || !model.cfg.ui.lyrics_follow {
        model.lyrics_scroll.min(total.saturating_sub(1))
    } else {
        let current = model.lyrics.current_index(model.position_ms());
        current
            .map(|index| index.saturating_sub(body_height / 2))
            .unwrap_or(0)
            .min(total.saturating_sub(body_height))
    }
}

/// Height of the lyrics body (the column minus its header row), or None when
/// the lyrics column is hidden.
pub fn lyrics_body_height(_model: &Model, layout: &Layout) -> Option<usize> {
    let rect = layout.lyrics?;
    if rect.height <= 1 {
        return None;
    }
    Some(rect.height.saturating_sub(1) as usize)
}

fn info_lines(frame: &mut Frame, model: &Model, _ctx: &DrawCtx, area: Rect) {
    let pal = &model.palette;
    let width = area.width as usize;
    if width == 0 || area.height == 0 {
        return;
    }
    let bottom = area.y + area.height;
    let mut y = area.y;
    let status = model.status.as_ref();
    let Some(track) = status.and_then(|s| s.track.as_ref()) else {
        let row = Row::new()
            .text(
                tr(model.lang, "— 未在播放 —", "- nothing playing -"),
                pal.fg(TokenId::TextMuted),
                width,
            )
            .finish(width);
        put(frame, Rect::new(area.x, y, area.width, 1), row);
        return;
    };
    let title = Row::new()
        .text(&track.title, super::bold(pal.fg(TokenId::TextPrimary)), width)
        .finish(width);
    put(frame, Rect::new(area.x, y, area.width, 1), title);
    y += 1;
    if y >= bottom {
        return;
    }
    let subtitle = format!("{} \u{00b7} {}", track.artist, track.album);
    let row = Row::new()
        .text(&subtitle, pal.fg(TokenId::TextSecondary), width)
        .finish(width);
    put(frame, Rect::new(area.x, y, area.width, 1), row);
    y += 1;
    if y >= bottom {
        return;
    }
    let mut meta = String::new();
    if let Some(status) = status {
        if let Some(pos) = status.queue_pos {
            meta.push_str(&format!("{}/{}", pos + 1, status.queue_len));
            meta.push_str("   ");
        }
    }
    meta.push_str(&format_mm_ss(track.duration_ms));
    if let Some(library_track) = model.current_library_track() {
        if let Some(year) = library_track.year {
            meta.push_str(&format!("   {year}"));
        }
        if let (Some(disc), Some(no)) = (library_track.disc_no, library_track.track_no) {
            meta.push_str(&format!("   disc {disc} \u{00b7} track {no}"));
        }
    }
    let row = Row::new()
        .text(&meta, pal.fg(TokenId::TextMuted), width)
        .finish(width);
    put(frame, Rect::new(area.x, y, area.width, 1), row);
    y += 1;
    if y >= bottom {
        return;
    }
    let path = text::truncate_middle(&track.path, width);
    let row = Row::new()
        .text(&path, pal.fg(TokenId::TextMuted), width)
        .finish(width);
    put(frame, Rect::new(area.x, y, area.width, 1), row);
}

fn spectrum(frame: &mut Frame, model: &Model, rect: Rect) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let pal = &model.palette;
    let levels = model.glyphs.spectrum_levels();
    let rows = rect.height as usize;
    let total = model.spectrum.bands.len().min(rect.width as usize);
    for index in 0..total {
        let value = model
            .spectrum
            .bands
            .get(index)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let peak = model
            .spectrum
            .peaks
            .get(index)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let scaled = value * rows as f32;
        let full = scaled.floor() as usize;
        let fraction = scaled - full as f32;
        let peak_row = ((peak * rows as f32).round() as usize).min(rows);
        let token = if index < total / 3 {
            TokenId::SpectrumLow
        } else if index < (2 * total) / 3 {
            TokenId::SpectrumMid
        } else {
            TokenId::SpectrumHigh
        };
        for row_index in 0..rows {
            let from_bottom = rows - 1 - row_index;
            let (glyph, style) = if from_bottom < full {
                (levels[levels.len() - 1].to_string(), pal.fg(token))
            } else if from_bottom == full && fraction > 0.05 {
                let step = ((fraction * levels.len() as f32) as usize).min(levels.len() - 1);
                (levels[step].to_string(), pal.fg(token))
            } else if peak > 0.0 && from_bottom + 1 == peak_row {
                (model.glyphs.peak().to_string(), pal.fg(TokenId::SpectrumPeak))
            } else {
                (" ".to_string(), Style::default())
            };
            if model.cfg.graphics.spectrum_style == SpectrumStyle::Peaks
                && from_bottom + 1 != peak_row
                && from_bottom >= full
            {
                continue;
            }
            let row = Row::new().text(&glyph, style, 1);
            put(
                frame,
                Rect::new(rect.x + index as u16, rect.y + row_index as u16, 1, 1),
                row.finish(1),
            );
        }
    }
}

pub(super) fn cover_fallback(frame: &mut Frame, model: &Model, ctx: &DrawCtx, rect: Rect) {
    let pal = &model.palette;
    match ctx.cover.state() {
        CoverState::Loading { .. } => {
            let frames = model.glyphs.shimmer();
            let index = model.anim.shimmer_frame(ctx.now).unwrap_or(0);
            let glyph = if model.anim.enabled {
                frames[index % frames.len()]
            } else {
                frames[0]
            };
            for row in 0..rect.height {
                let line = Row::new()
                    .text(
                        &glyph.repeat(rect.width as usize),
                        pal.fg(TokenId::BorderSubtle),
                        rect.width as usize,
                    )
                    .finish(rect.width as usize);
                put(frame, Rect::new(rect.x, rect.y + row, rect.width, 1), line);
            }
        }
        CoverState::Ready => {
            if let Some(image) = ctx.cover.decoded() {
                let lines = crate::graphics::blocks_lines(
                    image.as_ref(),
                    rect.width,
                    rect.height,
                    !model.is_playing(),
                );
                for (offset, line) in lines.into_iter().enumerate() {
                    if offset as u16 >= rect.height {
                        break;
                    }
                    Paragraph::new(line).render(
                        Rect::new(rect.x, rect.y + offset as u16, rect.width, 1),
                        frame.buffer_mut(),
                    );
                }
            }
        }
        CoverState::Failed(_) => {
            let label = tr(model.lang, "! cover", "! cover");
            draw_placeholder(frame, model, rect, label, TokenId::StateDanger);
        }
        _ => {
            let label = tr(model.lang, "no cover", "no cover");
            draw_placeholder(frame, model, rect, label, TokenId::TextMuted);
        }
    }
}

fn draw_placeholder(
    frame: &mut Frame,
    model: &Model,
    rect: Rect,
    label: &str,
    token: TokenId,
) {
    let pal = &model.palette;
    let width = rect.width as usize;
    let mid = rect.height / 2;
    for row in 0..rect.height {
        let mut builder = Row::new();
        if row == 0 || row + 1 == rect.height {
            builder = builder.text(
                &model.glyphs.hline().repeat(width),
                pal.fg(TokenId::BorderSubtle),
                width,
            );
        } else if row == mid {
            let pad = width.saturating_sub(text::width(label)) / 2;
            builder = builder
                .spaces(pad)
                .text(label, pal.fg(token), width.saturating_sub(pad));
        }
        put(
            frame,
            Rect::new(rect.x, rect.y + row, rect.width, 1),
            builder.finish(width),
        );
    }
}

fn cover_frame(frame: &mut Frame, model: &Model, rect: Rect, bounds: Rect) {
    // H2: the frame is drawn strictly outside the cover rectangle.
    let pal = &model.palette;
    let style = pal.fg(TokenId::BorderSubtle);
    let glyph_h = model.glyphs.hline();
    let glyph_v = model.glyphs.vline();
    if rect.y > bounds.y {
        let row = Row::new()
            .text(&glyph_h.repeat(rect.width as usize), style, rect.width as usize)
            .finish(rect.width as usize);
        put(frame, Rect::new(rect.x, rect.y - 1, rect.width, 1), row);
    }
    if rect.y + rect.height < bounds.y + bounds.height {
        let row = Row::new()
            .text(&glyph_h.repeat(rect.width as usize), style, rect.width as usize)
            .finish(rect.width as usize);
        put(frame, Rect::new(rect.x, rect.y + rect.height, rect.width, 1), row);
    }
    if rect.x > bounds.x {
        for row in 0..rect.height {
            let line = Row::new().text(glyph_v, style, 1).finish(1);
            put(frame, Rect::new(rect.x - 1, rect.y + row, 1, 1), line);
        }
    }
    if rect.x + rect.width < bounds.x + bounds.width {
        for row in 0..rect.height {
            let line = Row::new().text(glyph_v, style, 1).finish(1);
            put(frame, Rect::new(rect.x + rect.width, rect.y + row, 1, 1), line);
        }
    }
}

pub(super) fn lyrics_panel(frame: &mut Frame, model: &Model, ctx: &DrawCtx, area: Rect) {
    let pal = &model.palette;
    let width = area.width as usize;
    if area.height == 0 || width == 0 {
        return;
    }
    let offset = model.lyrics.effective_offset_ms();
    let manual = model
        .lyrics_manual_until
        .map(|until| ctx.now < until)
        .unwrap_or(false);
    let mut header = Row::new().text(tr(model.lang, "歌词", "lyrics"), pal.fg(TokenId::TextSecondary), 8);
    if offset != 0 {
        header = header.spaces(1).text(
            &format!("offset {:+}ms", offset),
            pal.fg(TokenId::TextMuted),
            20,
        );
    }
    if !model.lyrics.plain.is_empty() {
        header = header.spaces(1).tag(pal, "PLAIN", TokenId::AccentSecondary);
    }
    if manual && width >= 34 {
        header = header.spaces(1).tag(pal, "MANUAL", TokenId::StateWarning);
    }
    put(frame, Rect::new(area.x, area.y, area.width, 1), header.finish(width));

    if area.height <= 1 {
        return;
    }
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
    let body_height = body.height as usize;

    if model.lyrics.is_empty() {
        // Empty state: centred horizontally and vertically inside the body.
        let mut lines: Vec<(&str, TokenId)> = vec![(
            tr(model.lang, "— 没有本地歌词 —", "- no local lyrics -"),
            TokenId::TextMuted,
        )];
        if body_height >= 3 && width >= 20 {
            lines.push((
                tr(
                    model.lang,
                    "支持同名 .lrc 与内嵌歌词标签",
                    "same-name .lrc sidecars and embedded tags are supported",
                ),
                TokenId::TextMuted,
            ));
        }
        let take = lines.len().min(body_height);
        let top = body.y + (body_height - take) as u16 / 2;
        for (row_index, (text_value, token)) in lines.into_iter().take(take).enumerate() {
            let piece = text::truncate(text_value, width);
            let w = text::width(&piece);
            let pad = width.saturating_sub(w) / 2;
            let row = Row::new()
                .spaces(pad)
                .text(&piece, pal.fg(token), width.saturating_sub(pad))
                .finish(width);
            put(frame, Rect::new(body.x, top + row_index as u16, body.width, 1), row);
        }
        return;
    }

    let position = model.position_ms();
    let current = model.lyrics.current_index(position);
    let total = if model.lyrics.lines.is_empty() {
        model.lyrics.plain.len()
    } else {
        model.lyrics.lines.len()
    };
    let scroll = lyrics_effective_scroll(model, body_height, ctx.now);

    for line in 0..body_height {
        let index = scroll + line;
        if index >= total {
            break;
        }
        let text_value = if model.lyrics.lines.is_empty() {
            model.lyrics.plain.get(index).cloned().unwrap_or_default()
        } else {
            model.lyrics.lines[index].text.clone()
        };
        let is_current = current == Some(index) && !model.lyrics.lines.is_empty();
        let token = if model.lyrics.lines.is_empty() {
            TokenId::TextSecondary
        } else if is_current {
            TokenId::LyricsCurrent
        } else if index < current.unwrap_or(0) {
            TokenId::LyricsPast
        } else {
            TokenId::LyricsFuture
        };
        let mut row = Row::new();
        if is_current {
            row = row
                .text(&model.glyphs.focus_bar().repeat(2), pal.fg(TokenId::AccentPrimary), 2)
                .spaces(1)
                .text(&text_value, super::bold(pal.fg(token)), width);
        } else {
            row = row.spaces(3).text(&text_value, pal.fg(token), width);
        }
        put(
            frame,
            Rect::new(body.x, body.y + line as u16, body.width, 1),
            row.finish(width),
        );
    }
}

pub fn draw(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let Some(area) = ctx.layout.stage_rect() else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    // A solid/tinted STAGE panel would hide the Kitty background image; while
    // the background is active the large surfaces stay terminal-default so the
    // picture shows through.
    if model.cfg.ui.background != BackgroundMode::Terminal && !model.background_image_active {
        fill(frame, area, model.palette.bg(TokenId::BgSurface));
    }

    if let Some(rect) = ctx.layout.cover {
        if super::image_visible(ctx.cover) {
            // Hard constraint H1: no background and no glyph inside.
            clear(frame, rect);
            if model.cfg.ui.show_cover_frame {
                cover_frame(frame, model, rect, area);
            }
        } else {
            cover_fallback(frame, model, ctx, rect);
        }
    }
    if let Some(rect) = ctx.layout.info {
        info_lines(frame, model, ctx, rect);
    }
    if let Some(rect) = ctx.layout.spectrum {
        spectrum(frame, model, rect);
    }
    if let Some(rect) = ctx.layout.lyrics {
        lyrics_panel(frame, model, ctx, rect);
    }
}
