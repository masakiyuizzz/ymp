//! Bottom band: transport with clickable buttons, progress (click/drag seek),
//! ticks and compact key hints.

use ratatui::layout::Rect;
use ratatui::Frame;

use crate::daemon::protocol::format_mm_ss;
use crate::theme::TokenId;

use super::super::layout::Layout;
use super::super::model::{ConnState, Focus, Model};
use super::super::strings::{action_label, tr};
use super::super::text;
use super::{bold, put, DrawCtx, Row};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportAction {
    Prev,
    PlayPause,
    Next,
}

fn transport_labels(model: &Model, layout: &Layout) -> [String; 3] {
    let playing = model.is_playing();
    if layout.cols >= 80 {
        [
            "[prev]".to_string(),
            if playing { "[pause]".to_string() } else { "[play]".to_string() },
            "[next]".to_string(),
        ]
    } else {
        [
            "[<<]".to_string(),
            if playing { "[||]".to_string() } else { "[>]".to_string() },
            "[>>]".to_string(),
        ]
    }
}

/// Clickable transport buttons, shaped exactly like `transport()` draws them.
pub fn transport_buttons(model: &Model, layout: &Layout) -> Vec<(Rect, TransportAction)> {
    let area = layout.transport;
    if area.width == 0 {
        return Vec::new();
    }
    let labels = transport_labels(model, layout);
    let actions = [
        TransportAction::Prev,
        TransportAction::PlayPause,
        TransportAction::Next,
    ];
    let mut out = Vec::new();
    let mut x = area.x;
    let end = area.x + area.width;
    for (label, action) in labels.iter().zip(actions) {
        let w = text::width(label) as u16;
        if x + w > end {
            break;
        }
        out.push((Rect::new(x, area.y, w, 1), action));
        x += w + 1;
    }
    out
}

fn transport(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let area = ctx.layout.transport;
    if area.width == 0 {
        return;
    }
    let pal = &model.palette;
    let width = area.width as usize;
    let status = model.status.as_ref();
    let labels = transport_labels(model, ctx.layout);

    for (label, (rect, action)) in labels.iter().zip(transport_buttons(model, ctx.layout)) {
        let style = match action {
            TransportAction::PlayPause => bold(pal.fg(TokenId::AccentPrimary)),
            _ => pal.fg(TokenId::TextSecondary),
        };
        let row = Row::new()
            .text(label, style, rect.width as usize)
            .finish(rect.width as usize);
        put(frame, rect, row);
    }
    let buttons = transport_buttons(model, ctx.layout);
    let used_right = buttons
        .last()
        .map(|(rect, _)| rect.x + rect.width)
        .unwrap_or(area.x);
    let text_x = (used_right + 2).min(area.x + area.width);

    let (title, subtitle) = match status.and_then(|s| s.track.as_ref()) {
        Some(track) => (
            track.title.clone(),
            format!("{} \u{00b7} {}", track.artist, track.album),
        ),
        None => (
            tr(model.lang, "— 未在播放 —", "- nothing playing -").to_string(),
            tr(model.lang, "[space] 播放选中项", "[space] play the selection").to_string(),
        ),
    };
    let position = format_mm_ss(model.position_ms() / 1000 * 1000);
    let duration = if model.duration_ms() == 0 {
        "--:--".to_string()
    } else {
        format_mm_ss(model.duration_ms())
    };
    let mut right = format!("{position} / {duration}");
    if let Some(status) = status {
        if let Some(pos) = status.queue_pos {
            if width >= 70 {
                right.push_str(&format!("   Q {}/{}", pos, status.queue_len));
            }
        }
    }
    let right_width = text::width(&right);
    let right_x = area.x + area.width.saturating_sub(right_width as u16);
    if right_x <= text_x {
        // Ultra narrow: skip the title, keep the time.
        let row = Row::new().text(&right, pal.fg(TokenId::TextSecondary), right_width);
        put(
            frame,
            Rect::new(right_x, area.y, right_width as u16, 1),
            row.finish(right_width),
        );
        return;
    }
    let text_budget = (right_x - text_x).saturating_sub(1) as usize;
    let mut row = Row::new().text_fit(&title, bold(pal.fg(TokenId::TextPrimary)), text_budget);
    if row.used() + 3 + text::width(&subtitle) <= text_budget {
        row = row
            .spaces(1)
            .text_fit("\u{2014}", pal.fg(TokenId::TextMuted), text_budget)
            .spaces(1)
            .text_fit(&subtitle, pal.fg(TokenId::TextSecondary), text_budget);
    }
    let line = row.finish(text_budget);
    put(
        frame,
        Rect::new(text_x, area.y, text_budget as u16, 1),
        line,
    );
    let right_row = Row::new().text(&right, pal.fg(TokenId::TextSecondary), right_width);
    put(
        frame,
        Rect::new(right_x, area.y, right_width as u16, 1),
        right_row.finish(right_width),
    );
}

fn progress(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let Some(area) = ctx.layout.progress else {
        return;
    };
    if area.width == 0 {
        return;
    }
    let pal = &model.palette;
    let glyphs = &model.glyphs;
    let width = area.width as usize;
    let duration = model.duration_ms();
    let position = model.position_ms().min(duration.max(1));
    let mut row = Row::new();

    if duration == 0 {
        let line = Row::new()
            .text(
                &glyphs.progress_buffered().repeat(width),
                pal.fg(TokenId::ProgressTrack),
                width,
            )
            .finish(width);
        put(frame, area, line);
        return;
    }

    let head_col = ((position as u128 * width as u128) / duration as u128) as usize;
    let head_col = head_col.min(width.saturating_sub(1));
    let track_glyph = if model.is_buffering() {
        glyphs.progress_buffered()
    } else {
        glyphs.progress_track()
    };
    if head_col > 0 {
        row = row.text(
            &glyphs.progress_played().repeat(head_col),
            pal.fg(TokenId::ProgressPlayed),
            head_col,
        );
    }
    let head_glyph = if model.is_playing() {
        glyphs.progress_head()
    } else {
        glyphs.progress_head_paused()
    };
    let head_style = if model.is_playing() {
        pal.fg(TokenId::ProgressHead)
    } else {
        pal.fg(TokenId::TextMuted)
    };
    row = row.text(head_glyph, head_style, 1);
    let rest = width.saturating_sub(head_col + 1);
    if rest > 0 {
        row = row.text(
            &track_glyph.repeat(rest),
            pal.fg(TokenId::ProgressTrack),
            rest,
        );
    }
    put(frame, area, row.finish(width));

    if let Some(drag) = model.drag_seek {
        let preview = format!("-> {}", format_mm_ss(drag / 1000 * 1000));
        let preview_width = text::width(&preview).min(width);
        let row = Row::new().text(&preview, pal.fg(TokenId::AccentPrimary), preview_width);
        put(
            frame,
            Rect::new(area.x + area.width - preview_width as u16, area.y, preview_width as u16, 1),
            row.finish(preview_width),
        );
    }
}

fn ticks(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let Some(area) = ctx.layout.ticks else {
        return;
    };
    let width = area.width as usize;
    let mut line = String::new();
    for column in 0..width {
        if column % 5 == 0 {
            line.push_str(model.glyphs.tick());
        } else {
            line.push(' ');
        }
    }
    let row = Row::new().text(&line, model.palette.fg(TokenId::ProgressTick), width);
    put(frame, area, row.finish(width));
}

fn hint_items(model: &Model) -> Vec<(&'static str, &'static str)> {
    let mut items: Vec<(&'static str, &'static str)> = Vec::new();
    if !model.overlays.is_empty() {
        return items;
    }
    if model.searching {
        items.push(("play_selected", ""));
        items.push(("back", ""));
        items.push(("next", ""));
        items.push(("prev", ""));
        return items;
    }
    match model.focus {
        Focus::List => {
            items.push(("play_pause", ""));
            items.push(("help", ""));
            items.push(("search", ""));
            items.push(("queue_view", ""));
            items.push(("cycle_view", ""));
            items.push(("toggle_lyrics", ""));
            items.push(("seek_forward", ""));
        }
        Focus::Stage => {
            items.push(("toggle_lyrics", ""));
            items.push(("toggle_cover", ""));
            items.push(("toggle_spectrum", ""));
            items.push(("stage_cycle", ""));
            items.push(("focus_cycle", ""));
            items.push(("help", ""));
        }
        Focus::Queue => {
            items.push(("play_selected", ""));
            items.push(("queue_move_up", ""));
            items.push(("remove_from_queue", ""));
            items.push(("clear_queue", ""));
            items.push(("focus_cycle", ""));
            items.push(("help", ""));
        }
    }
    items
}

fn hints(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    let Some(area) = ctx.layout.hints else {
        return;
    };
    let pal = &model.palette;
    let width = area.width as usize;
    let mut row = Row::new();
    let limit = ctx.layout.width_tier.hint_items();
    for (index, (action, _)) in hint_items(model).into_iter().enumerate() {
        if index >= limit {
            break;
        }
        let key = model.keymap.primary_key(action).unwrap_or("-");
        let label = action_label(model.lang, action).unwrap_or(action);
        let key_text = format!("[{key}]");
        let item_width = text::width(&key_text) + 1 + text::width(label) + 2;
        if row.used() + item_width > width {
            break;
        }
        row = row
            .text(&key_text, pal.fg(TokenId::HintKey), width)
            .spaces(1)
            .text(label, pal.fg(TokenId::HintLabel), width)
            .spaces(2);
    }
    if model.anim.detach_flash_on(ctx.now) {
        let flash = tr(model.lang, "♪ 信号仍在发射", "signal still on air");
        let row = Row::new().text(flash, pal.fg(TokenId::AccentPrimary), width);
        put(frame, area, row.finish(width));
        return;
    }
    if matches!(model.conn, ConnState::Reconnecting { .. }) {
        let message = tr(model.lang, "正在重连会话 …", "reconnecting to the session ...");
        let row = Row::new().text(message, pal.fg(TokenId::StateWarning), width);
        put(frame, area, row.finish(width));
        return;
    }
    put(frame, area, row.finish(width));
}

pub fn draw(frame: &mut Frame, model: &Model, ctx: &DrawCtx) {
    transport(frame, model, ctx);
    progress(frame, model, ctx);
    ticks(frame, model, ctx);
    hints(frame, model, ctx);
}
