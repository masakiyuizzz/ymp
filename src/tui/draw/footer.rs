//! Full-width transport bar (design §3.4).
//!
//! Pinned to `0..cols-1`; 4 rows at ≥68 columns (rule + 3 content rows), 3 rows
//! below 68. Sheets keep it visible; full pages and modals hide it.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::{bold, clear_fill, fill, put_text, text};
use super::super::clef_icon;
use super::super::layout::Layout;
use super::super::model::Model;
use super::super::strings::{mode_label, tr};
use super::super::spectrum::draw_mini_spectrum;
use crate::theme::TokenId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportHit {
    Prev,
    PlayPause,
    Next,
    Mode,
    Volume,
    Progress,
    Cover,
}

pub fn hits(model: &Model, layout: &Layout) -> Vec<(Rect, TransportHit)> {
    let mut out = vec![
        (layout.transport_prev, TransportHit::Prev),
        (layout.transport_play, TransportHit::PlayPause),
        (layout.transport_next, TransportHit::Next),
        (layout.transport_progress, TransportHit::Progress),
        (layout.transport_cover, TransportHit::Cover),
    ];
    if layout.transport_mode.width > 0 {
        out.push((layout.transport_mode, TransportHit::Mode));
        out.push((layout.transport_volume, TransportHit::Volume));
    }
    out.retain(|(rect, _)| rect.width > 0 && rect.height > 0);
    let _ = model;
    out
}

/// Deterministic half-block placeholder artwork inside a rect (Blocks tier).
/// Now the embedded alto-clef icon (4×2 mini cover included); the seed is kept
/// for API stability.
pub fn draw_placeholder_art(buf: &mut Buffer, rect: Rect, model: &Model, _seed: u64) {
    clef_icon::draw_clef_icon(buf, rect, model, false);
}

/// Split the transport volume widget rect into its label field and its visible
/// slider bar. The label field is pinned to 4 columns (`100%` / `静音` / `MUTE`)
/// and the bar fills the remaining columns after a one-column gap; any non-empty
/// rect keeps at least one column for the bar.
fn volume_parts(rect: Rect) -> Option<(Rect, Rect)> {
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    let label_w = 4.min(rect.width.saturating_sub(1));
    let (label_w, bar_x, bar_w) = if rect.width >= label_w + 2 {
        (label_w, rect.x + label_w + 1, rect.width - label_w - 1)
    } else {
        (label_w, rect.x + label_w, rect.width.saturating_sub(label_w).max(1))
    };
    Some((
        Rect::new(rect.x, rect.y, label_w, 1),
        Rect::new(bar_x, rect.y, bar_w, 1),
    ))
}

/// Visible mini slider rect of the transport volume widget. The drawn bar and
/// the pointer-to-volume mapping in `app.rs` both use this rect, so the mouse
/// always lands on the slider the user sees. `None` for a zero-size rect.
pub fn volume_bar_rect(rect: Rect) -> Option<Rect> {
    volume_parts(rect).map(|(_, bar)| bar)
}

/// Column of the slider head for `volume` (0..=100) on a bar `width` columns
/// wide: the same mapping as the progress bar (round to the nearest column).
fn volume_head(volume: u8, width: u16) -> usize {
    let w = width as usize;
    if w == 0 {
        return 0;
    }
    let ratio = (volume.min(100) as f32 / 100.0).clamp(0.0, 1.0);
    ((ratio * (w - 1) as f32).round() as usize).min(w - 1)
}

/// Draw the compact volume readout: a 4-column right-aligned label
/// (`70%` / `100%` / `静音` / `MUTE`) followed by a visible mini slider built from
/// the progress-bar tokens (filled `━`, head `●`, track `─`).
///
/// Shared by the transport bar (`layout.transport_volume`) and the stage
/// page's left info block; `footer::volume_bar_rect(rect)` always yields the
/// visible slider bar inside `rect` for pointer mapping.
pub(crate) fn draw_volume_widget(buf: &mut Buffer, model: &Model, rect: Rect, volume: u8, label: &str) {
    let pal = &model.palette;
    let Some((label_rect, bar)) = volume_parts(rect) else {
        return;
    };
    if label_rect.width > 0 {
        let shown = text::truncate(label, label_rect.width as usize);
        let pad = (label_rect.width as usize).saturating_sub(text::width(&shown));
        if pad < label_rect.width as usize {
            put_text(
                buf,
                label_rect.x + pad as u16,
                label_rect.y,
                label_rect.width.saturating_sub(pad as u16),
                &shown,
                pal.fg(TokenId::TextSecondary),
            );
        }
    }
    let head = volume_head(volume, bar.width);
    let visible = bar.intersection(*buf.area());
    for x in visible.left()..visible.right() {
        let i = (x - bar.x) as usize;
        let cell = &mut buf[(x, bar.y)];
        if i < head {
            cell.set_symbol("━");
            cell.set_style(pal.fg(TokenId::ProgressPlayed));
        } else if i == head {
            cell.set_symbol("●");
            cell.set_style(pal.fg(TokenId::ProgressHead));
        } else {
            cell.set_symbol("─");
            cell.set_style(pal.fg(TokenId::ProgressTrack));
        }
    }
}

/// Progress bar rendered into `rect` (one row).
pub fn draw_progress(buf: &mut Buffer, model: &Model, rect: Rect, position_ms: u64, duration_ms: u64) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let pal = &model.palette;
    let style = model.cfg.ui.progress_style;
    let ratio = if duration_ms == 0 {
        0.0
    } else {
        (position_ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
    };
    let w = rect.width as usize;
    let head = ((ratio * (w.saturating_sub(1)) as f32).round() as usize).min(w.saturating_sub(1));
    let played_glyph = match style {
        crate::config::ProgressStyle::Scale => "━",
        crate::config::ProgressStyle::Bar => "█",
        crate::config::ProgressStyle::Minimal => "─",
    };
    let track_glyph = "─";
    for i in 0..w {
        let x = rect.x + i as u16;
        let cell = &mut buf[(x, rect.y)];
        if i < head {
            cell.set_symbol(played_glyph);
            cell.set_style(pal.fg(TokenId::ProgressPlayed));
        } else if i == head {
            cell.set_symbol(if style == crate::config::ProgressStyle::Minimal { "●" } else { "●" });
            cell.set_style(pal.fg(TokenId::ProgressHead));
        } else {
            cell.set_symbol(track_glyph);
            cell.set_style(pal.fg(TokenId::ProgressTrack));
        }
    }
}

fn context_hints(model: &Model) -> Vec<(String, &'static str)> {
    let lang = model.lang;
    let key = |action: &str, fallback: &str| {
        model
            .keymap
            .primary_key(action)
            .map(super::super::input::pretty_key)
            .unwrap_or_else(|| fallback.to_string())
    };
    vec![
        (key("stage", "Ctrl+F"), tr(lang, "舞台", "Stage")),
        (key("search", "/"), tr(lang, "搜索", "Search")),
        (key("queue_view", "v"), tr(lang, "队列", "Queue")),
        (key("cycle_view", "s"), tr(lang, "设置", "Settings")),
        (key("help", "?"), tr(lang, "帮助", "Help")),
        (key("command_palette", "Ctrl+K"), tr(lang, "命令", "Commands")),
    ]
}

pub fn draw(buf: &mut Buffer, model: &Model, ctx: &super::DrawCtx) {
    let layout = ctx.layout;
    let pal = &model.palette;
    let rect = layout.transport;
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let bg = pal.pair(TokenId::TextSecondary, TokenId::BgElevated);
    clear_fill(buf, rect, bg);
    // Top rule across the full width.
    super::rule(buf, Rect::new(0, rect.y, rect.width, 1), pal.fg(TokenId::BorderSubtle), "─");
    let lang = model.lang;
    let cy = layout.transport_content_y;
    let wide = layout.cols >= 68;

    // 1) Mini cover (4x2) with placeholder half-block art.
    let cover = layout.transport_cover;
    let seed = model
        .status
        .as_ref()
        .and_then(|s| s.track.as_ref())
        .map(|t| t.path.bytes().fold(7u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64)))
        .unwrap_or(0);
    draw_placeholder_art(buf, cover, model, seed);

    // 2) Row 1: title + state, time, mini spectrum.
    let track = model.status.as_ref().and_then(|s| s.track.as_ref());
    let (title, sub) = match track {
        Some(track) => (
            track.title.clone(),
            if model.is_playing() {
                tr(lang, "正在播放", "Now playing").to_string()
            } else if model.is_buffering() {
                tr(lang, "缓冲中", "Buffering").to_string()
            } else if model.status.as_ref().map(|s| s.state == crate::daemon::PlaybackState::Paused).unwrap_or(false) {
                tr(lang, "已暂停", "Paused").to_string()
            } else {
                tr(lang, "待播", "Ready").to_string()
            },
        ),
        None => (
            tr(lang, "未在播放", "Nothing playing").to_string(),
            tr(lang, "按 Space 开始", "Press Space to start").to_string(),
        ),
    };
    let title_x = cover.x + cover.width + 1;
    let spec = layout.transport_spec;
    let time_text = format!(
        "{} / {}",
        super::fmt_time_config(model.position_ms(), model.cfg.ui.time_format),
        super::fmt_time_config(model.duration_ms(), model.cfg.ui.time_format)
    );
    let time_w = text::width(&time_text) as u16;
    let time_x = spec.x.saturating_sub(2 + time_w);
    let title_max = time_x.saturating_sub(title_x + 1);
    let title_style = bold(pal.fg(TokenId::TextPrimary));
    let used = put_text(buf, title_x, cy, title_max, &title, title_style);
    if title_max > used + 2 {
        let sub_style = pal.fg(TokenId::TextMuted);
        let _ = put_text(buf, title_x + used + 1, cy, title_max - used - 1, &sub, sub_style);
    }
    if time_w > 0 && time_x > title_x {
        put_text(buf, time_x, cy, time_w, &time_text, pal.fg(TokenId::TextSecondary));
    }
    // Mini spectrum (W3 API); quiet spectrum still draws the lowest bar.
    let colors = [
        pal.color(TokenId::SpectrumLow).unwrap_or(ratatui::style::Color::Green),
        pal.color(TokenId::SpectrumMid).unwrap_or(ratatui::style::Color::Cyan),
        pal.color(TokenId::SpectrumHigh).unwrap_or(ratatui::style::Color::Yellow),
    ];
    if model.show_spectrum {
        draw_mini_spectrum(buf, spec, &model.spectrum.bands, colors);
    }

    // 3) Row 2: controls, mode, volume, progress, chip.
    let playing = model.is_playing();
    let ctrl_style = pal.fg(TokenId::TextPrimary);
    let play_style = bold(pal.fg(if playing { TokenId::AccentPrimary } else { TokenId::TextPrimary }));
    put_text(buf, layout.transport_prev.x, layout.transport_prev.y, 3, "⏮", ctrl_style);
    put_text(buf, layout.transport_play.x, layout.transport_play.y, 3, if playing { "⏸" } else { "▶" }, play_style);
    put_text(buf, layout.transport_next.x, layout.transport_next.y, 3, "⏭", ctrl_style);
    if wide {
        let (order, repeat) = model
            .status
            .as_ref()
            .map(|s| (s.order, s.repeat))
            .unwrap_or((crate::core::PlaybackOrder::Seq, crate::core::Repeat::Off));
        put_text(buf, layout.transport_mode.x, layout.transport_mode.y, layout.transport_mode.width, mode_label(lang, order, repeat), pal.fg(TokenId::TextSecondary));
        // While dragging the volume readout previews the drag value (0..=100,
        // 5% steps); muting still shows the muted label unless dragging.
        let volume = model.drag_volume.unwrap_or_else(|| {
            model
                .status
                .as_ref()
                .map(|s| s.volume)
                .unwrap_or(model.cfg.playback.volume)
        });
        let muted = model.drag_volume.is_none()
            && model.status.as_ref().map(|s| s.muted).unwrap_or(false);
        let label = if muted {
            tr(lang, "静音", "MUTE").to_string()
        } else {
            format!("{volume}%")
        };
        draw_volume_widget(buf, model, layout.transport_volume, volume, &label);
    }
    draw_progress(buf, model, layout.transport_progress, model.position_ms(), model.duration_ms());
    let chip = model.transport_chip_text();
    let chip_style = if model.is_buffering() {
        pal.fg(TokenId::StateWarning)
    } else {
        pal.fg(TokenId::TextMuted)
    };
    super::put_right(buf, layout.transport_chip.x + layout.transport_chip.width, layout.transport_chip.y, layout.transport_chip.width, &chip, chip_style);

    // 4) Row 3: one line of context hints.
    if wide {
        let y = cy + 2;
        if model.cfg.ui.show_help_hints {
            let mut x = 1u16;
            let end = layout.cols.saturating_sub(1);
            let items = context_hints(model);
            let last = items.len().saturating_sub(1);
            for (index, (key, label)) in items.into_iter().enumerate() {
                let piece = format!("{key} {label}");
                let w = text::width(&piece) as u16;
                if x + w > end {
                    break;
                }
                let kw = put_text(buf, x, y, w, &key, pal.fg(TokenId::HintKey));
                put_text(buf, x + kw, y, w.saturating_sub(kw), " ", pal.fg(TokenId::HintLabel));
                put_text(buf, x + kw + 1, y, w.saturating_sub(kw + 1), label, pal.fg(TokenId::HintLabel));
                x += w;
                if index < last && x + 3 <= end {
                    put_text(buf, x, y, 3, " · ", pal.fg(TokenId::TextMuted));
                    x += 3;
                }
            }
        }
    }
    let _ = fill;
}
