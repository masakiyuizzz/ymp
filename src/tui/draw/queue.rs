//! Queue panel in the left pane: expanded panel (header + rows), draggable
//! horizontal divider, and the one-row collapsed bar with a centred button.

use ratatui::layout::Rect;
use ratatui::Frame;

use crate::daemon::protocol::format_mm_ss;
use crate::theme::TokenId;

use super::super::layout::Layout;
use super::super::model::{Focus, Model};
use super::super::strings::tr;
use super::super::text;
use super::{bold, fill, put, DrawCtx, Row};

/// Panel rectangle of the expanded queue panel (if it is open).
pub fn panel_rect(_model: &Model, layout: &Layout) -> Option<Rect> {
    layout.queue
}

/// Clickable row rectangle inside a queue panel (one header row on top).
pub fn rows_rect_in(panel: Rect) -> Option<Rect> {
    if panel.width == 0 || panel.height <= 1 {
        return None;
    }
    Some(Rect::new(panel.x, panel.y + 1, panel.width, panel.height - 1))
}

/// The centred clickable label drawn on the collapsed queue bar.
pub fn bar_label(model: &Model, width: usize) -> String {
    let count = format!(
        "{}/{}",
        model.queue.queue_pos.map(|p| p + 1).unwrap_or(0),
        model.queue.queue_len
    );
    let arrow = model.glyphs.queue_expand();
    let full = match model.lang {
        crate::i18n::Lang::Cn => format!("{arrow} 队列 / QUEUE  \u{00b7}  {count}"),
        crate::i18n::Lang::En => format!("{arrow} QUEUE  \u{00b7}  {count}"),
    };
    if text::width(&full) <= width {
        return full;
    }
    let compact = match model.lang {
        crate::i18n::Lang::Cn => format!("{arrow} 队列 {count}"),
        crate::i18n::Lang::En => format!("{arrow} QUEUE {count}"),
    };
    text::truncate(&compact, width)
}

pub fn draw_bar(frame: &mut Frame, model: &Model, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pal = &model.palette;
    let width = area.width as usize;
    let expanded = model.queue_expanded && !model.view_hides_queue();
    let active = model.focus == Focus::Queue || expanded;
    if !model.background_image_active || model.cfg.ui.background != crate::config::BackgroundMode::Terminal {
        fill(
            frame,
            area,
            pal.bg(if active {
                TokenId::BgElevated
            } else {
                TokenId::BgSurface
            }),
        );
    }
    let label = bar_label(model, width.saturating_sub(2).max(1));
    let label_w = text::width(&label).min(width);
    let x = area.x + area.width.saturating_sub(label_w as u16) / 2;
    let style = if active {
        bold(pal.fg(TokenId::AccentPrimary))
    } else {
        pal.fg(TokenId::AccentSecondary)
    };
    let row = Row::new().text(&label, style, width).finish(width);
    put(frame, Rect::new(x, area.y, label_w as u16, 1), row);
    // Subtle full-width underline-ish edges so the bar reads as a button strip.
    let edge_style = pal.fg(TokenId::BorderSubtle);
    let glyph = model.glyphs.hline();
    let edge = Row::new()
        .text(glyph, edge_style, 1)
        .finish(1);
    put(frame, Rect::new(area.x, area.y, 1, 1), edge.clone());
    put(
        frame,
        Rect::new(area.x + area.width.saturating_sub(1), area.y, 1, 1),
        edge,
    );
}

pub fn draw_divider(frame: &mut Frame, model: &Model, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pal = &model.palette;
    let width = area.width as usize;
    let focused = model.focus == Focus::Queue || model.drag_handle == super::super::model::DragHandle::QueueDivider;
    let style = if focused {
        pal.fg(TokenId::BorderStrong)
    } else {
        pal.fg(TokenId::BorderSubtle)
    };
    let line = Row::new()
        .text(&model.glyphs.hline().repeat(width), style, width)
        .finish(width);
    put(frame, area, line);
    let grip = format!(" {} ", model.glyphs.menu_mark());
    let grip = grip.as_str();
    let grip_w = text::width(grip);
    if width >= grip_w + 2 {
        let x = area.x + (area.width - grip_w as u16) / 2;
        let grip_style = if focused {
            bold(pal.fg(TokenId::AccentPrimary))
        } else {
            pal.fg(TokenId::TextMuted)
        };
        let row = Row::new().text(grip, grip_style, grip_w).finish(grip_w);
        put(frame, Rect::new(x, area.y, grip_w as u16, 1), row);
    }
}

pub fn draw(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    if let Some(area) = ctx.layout.queue {
        draw_panel(frame, model, area);
    } else if let Some(bar) = ctx.layout.queue_bar {
        draw_bar(frame, model, bar);
    }
    if let Some(divider) = ctx.layout.queue_divider {
        draw_divider(frame, model, divider);
    }
}

pub fn draw_panel(frame: &mut Frame, model: &Model, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let pal = &model.palette;
    let width = area.width as usize;
    let focused = model.focus == Focus::Queue;

    let order = match model.queue.order {
        crate::core::PlaybackOrder::Seq => "SEQ",
        crate::core::PlaybackOrder::Rev => "REV",
        crate::core::PlaybackOrder::Shuffle => "SHUF",
    };
    let repeat = match model.queue.repeat {
        crate::core::Repeat::Off => "",
        crate::core::Repeat::All => " \u{00b7} LOOP",
        crate::core::Repeat::One => " \u{00b7} LOOP 1",
    };
    let pos_count = format!(
        "{}/{}",
        model.queue.queue_pos.map(|p| p + 1).unwrap_or(0),
        model.queue.queue_len
    );
    let arrow = model.glyphs.queue_collapse();
    let title = if width < 24 {
        // Narrow left pane: keep the count visible instead of truncating it.
        match model.lang {
            crate::i18n::Lang::Cn => format!("{arrow} 队列 {pos_count}"),
            crate::i18n::Lang::En => format!("{arrow} QUEUE {pos_count}"),
        }
    } else if model.lang == crate::i18n::Lang::Cn {
        format!("{arrow} 队列 / QUEUE {pos_count}{}{}", format_args!(" \u{00b7} {order}"), repeat)
    } else {
        format!("{arrow} QUEUE {pos_count}{}{}", format_args!(" \u{00b7} {order}"), repeat)
    };
    if !model.background_image_active
        || model.cfg.ui.background != crate::config::BackgroundMode::Terminal
    {
        fill(frame, area, pal.bg(TokenId::BgSurface));
    }
    let header_style = if focused {
        bold(pal.fg(TokenId::AccentPrimary))
    } else {
        pal.fg(TokenId::TextSecondary)
    };
    let header = Row::new().text(&title, header_style, width).finish(width);
    put(frame, Rect::new(area.x, area.y, area.width, 1), header);

    let body = Rect::new(area.x, area.y + 1, area.width, area.height.saturating_sub(1));
    if body.height == 0 {
        return;
    }
    if model.queue.items.is_empty() {
        let row = Row::new()
            .text(
                tr(model.lang, "— 队列为空 —", "- queue is empty -"),
                pal.fg(TokenId::TextMuted),
                width,
            )
            .finish(width);
        put(frame, Rect::new(body.x, body.y, body.width, 1), row);
        if body.height > 1 {
            let row = Row::new()
                .text(
                    tr(
                        model.lang,
                        "[enter] 播放选中项将建立队列",
                        "[enter] playing the selection builds the queue",
                    ),
                    pal.fg(TokenId::TextMuted),
                    width,
                )
                .finish(width);
            put(frame, Rect::new(body.x, body.y + 1, body.width, 1), row);
        }
        return;
    }

    let visible = body.height as usize;
    let offset = model.queue_offset.min(model.queue.items.len().saturating_sub(1));
    let index_width = 3usize;
    let duration = 5usize;
    let title_width = width.saturating_sub(2 + 1 + index_width + 2 + duration + 2);

    for line in 0..visible {
        let index = offset + line;
        let Some(entry) = model.queue.items.get(index) else {
            break;
        };
        let y = body.y + line as u16;
        let selected = index == model.queue_sel;
        let bar_style = if entry.current {
            pal.fg(TokenId::StatePlaying)
        } else if selected && focused {
            pal.fg(TokenId::StateFocus)
        } else if selected {
            pal.fg(TokenId::BorderStrong)
        } else {
            pal.fg(TokenId::BorderSubtle)
        };
        let muted_style = if selected {
            pal.fg(TokenId::TextSecondary)
        } else {
            pal.fg(TokenId::TextMuted)
        };
        let mut row = Row::new()
            .text(&model.glyphs.focus_bar().repeat(2), bar_style, 2)
            .spaces(1)
            .text(
                &format!("{:>width$}", entry.index + 1, width = index_width),
                muted_style,
                index_width,
            )
            .spaces(2);
        let title_style = if entry.current {
            bold(pal.fg(TokenId::TextPrimary))
        } else {
            pal.fg(TokenId::TextPrimary)
        };
        row = row.text(&entry.track.title, title_style, title_width.max(4));
        let artist_width = width.saturating_sub(row.used() + duration + 2);
        if artist_width > 6 {
            row = row
                .spaces(1)
                .text(&entry.track.artist, pal.fg(TokenId::TextSecondary), artist_width);
        }
        if width >= 30 {
            row = row
                .pad_to(width.saturating_sub(duration + 6))
                .text(
                    &format_mm_ss(entry.track.duration_ms),
                    muted_style,
                    duration,
                );
            if entry.current {
                row = row.spaces(1).tag(pal, "NOW", TokenId::AccentPrimary);
            }
        }
        if selected {
            fill(
                frame,
                Rect::new(body.x, y, body.width, 1),
                pal.bg(TokenId::BgSelection),
            );
        }
        put(frame, Rect::new(body.x, y, body.width, 1), row.finish(width));
    }
}

